//! Obsidian style search operators. `Parsed` splits a query into SQL filters on the docs, checks
//! on one chunk, and the plain words the hybrid search ranks by

use std::fmt::Write as _;

use crate::text::marks::REVIEW_TYPE;
use crate::text::scan::lines_with_offsets;

/// SQL clauses on the `docs` table, aliased `d`, each starting with ` AND`
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocFilter {
    pub clauses: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskKind {
    Any,
    Todo,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Atom {
    /// A bare word, or a quoted phrase when `phrase` is set
    Word {
        text: String,
        phrase: bool,
    },
    Path(String),
    File(String),
    Tag(String),
    Prop {
        key: String,
        value: Option<String>,
    },
    Line(String),
    Section(String),
    Task(TaskKind, String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Word,
    Doc,
    Chunk,
}

impl Atom {
    fn class(&self) -> Class {
        match self {
            Atom::Word { .. } => Class::Word,
            Atom::Path(_) | Atom::File(_) | Atom::Tag(_) | Atom::Prop { .. } => Class::Doc,
            Atom::Line(_) | Atom::Section(_) | Atom::Task(..) => Class::Chunk,
        }
    }

    fn operator(&self) -> Option<&'static str> {
        Some(match self {
            Atom::Word { .. } => return None,
            Atom::Path(_) => "path",
            Atom::File(_) => "file",
            Atom::Tag(_) => "tag",
            Atom::Prop { .. } => "property",
            Atom::Line(_) => "line",
            Atom::Section(_) => "section",
            Atom::Task(TaskKind::Any, _) => "task",
            Atom::Task(TaskKind::Todo, _) => "task-todo",
            Atom::Task(TaskKind::Done, _) => "task-done",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Item {
    atom: Atom,
    negate: bool,
    raw: String,
}

/// Items joined by `OR`, true when any one is. Groups are joined by AND
type Group = Vec<Item>;

/// An operator the query holds, for the chip under the search box
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chip {
    pub kind: &'static str,
    pub text: String,
    pub negated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parsed {
    groups: Vec<Group>,
}

enum Tok {
    Or,
    Item(Item),
}

pub fn parse(query: &str) -> Parsed {
    let mut toks = Vec::new();
    let mut at = 0;
    while at < query.len() {
        let rest = &query[at..];
        let trimmed = rest.trim_start();
        at += rest.len() - trimmed.len();
        if trimmed.is_empty() {
            break;
        }

        let (tok, used) = token(trimmed);
        at += used;
        if let Some(tok) = tok {
            toks.push(tok);
        }
    }

    let mut groups: Vec<Group> = Vec::new();
    let mut join = false;
    for tok in toks {
        match tok {
            Tok::Or => join = !groups.is_empty(),
            Tok::Item(item) => {
                match groups.last_mut() {
                    Some(last) if join => last.push(item),
                    _ => groups.push(vec![item]),
                }
                join = false;
            }
        }
    }

    // An OR across words, doc operators and chunk operators has no single place to run, so its
    // sides are read as AND
    let mut out = Vec::new();
    for group in groups {
        let first = group[0].atom.class();
        let mixed = group.iter().any(|item| item.atom.class() != first)
            || (first == Class::Word && group.iter().any(|item| item.negate));
        if mixed {
            out.extend(group.into_iter().map(|item| vec![item]));
        } else {
            out.push(group);
        }
    }
    Parsed { groups: out }
}

fn token(s: &str) -> (Option<Tok>, usize) {
    let negate = s.starts_with('-') && s[1..].chars().next().is_some_and(|c| !c.is_whitespace());
    let skip = usize::from(negate);
    let body = &s[skip..];

    if let Some(inner) = body.strip_prefix('"') {
        let (text, used) = match inner.find('"') {
            Some(end) => (&inner[..end], end + 2),
            None => (inner, inner.len() + 1),
        };
        let used = skip + used;
        let item = (!text.trim().is_empty()).then(|| Item {
            atom: Atom::Word {
                text: text.trim().to_string(),
                phrase: true,
            },
            negate,
            raw: s[..used].to_string(),
        });
        return (item.map(Tok::Item), used);
    }

    if let Some(inner) = body.strip_prefix('[')
        && let Some(end) = inner.find(']')
        && let Some(atom) = prop(&inner[..end])
    {
        let used = skip + end + 2;
        let item = Item {
            atom,
            negate,
            raw: s[..used].to_string(),
        };
        return (Some(Tok::Item(item)), used);
    }

    let end = body.find(char::is_whitespace).unwrap_or(body.len());
    let word = &body[..end];
    if let Some((name, after)) = word.split_once(':')
        && let Some(build) = operator(name)
    {
        let (value, value_used) = operator_value(&body[name.len() + 1..], after);
        if let Some(atom) = build(&value)
            && (!value.is_empty() || matches!(atom, Atom::Task(..)))
        {
            let used = skip + name.len() + 1 + value_used;
            let item = Item {
                atom,
                negate,
                raw: s[..used].to_string(),
            };
            return (Some(Tok::Item(item)), used);
        }
    }

    if !negate && word == "OR" {
        return (Some(Tok::Or), end);
    }
    let used = skip + end;
    let item = Item {
        atom: Atom::Word {
            text: word.to_string(),
            phrase: false,
        },
        negate,
        raw: s[..used].to_string(),
    };
    (Some(Tok::Item(item)), used)
}

/// The value after `name:`, quoted, in parentheses or bare, and how many bytes it took
fn operator_value(full: &str, bare: &str) -> (String, usize) {
    if let Some(inner) = full.strip_prefix('"') {
        return match inner.find('"') {
            Some(end) => (inner[..end].to_string(), end + 2),
            None => (inner.to_string(), full.len()),
        };
    }

    if let Some(inner) = full.strip_prefix('(') {
        return match inner.find(')') {
            Some(end) => (inner[..end].to_string(), end + 2),
            None => (inner.to_string(), full.len()),
        };
    }

    (bare.to_string(), bare.len())
}

type Build = fn(&str) -> Option<Atom>;

fn operator(name: &str) -> Option<Build> {
    let build: Build = match name.to_ascii_lowercase().as_str() {
        "path" => |v| Some(Atom::Path(v.trim().to_lowercase())),
        "file" => |v| Some(Atom::File(v.trim().to_lowercase())),
        "tag" => |v| Some(Atom::Tag(v.trim().trim_start_matches('#').to_lowercase())),
        "line" => |v| Some(Atom::Line(v.trim().to_lowercase())),
        "section" => |v| Some(Atom::Section(v.trim().to_lowercase())),
        "task" => |v| Some(Atom::Task(TaskKind::Any, v.trim().to_lowercase())),
        "task-todo" => |v| Some(Atom::Task(TaskKind::Todo, v.trim().to_lowercase())),
        "task-done" => |v| Some(Atom::Task(TaskKind::Done, v.trim().to_lowercase())),
        _ => return None,
    };
    Some(build)
}

fn prop(inner: &str) -> Option<Atom> {
    let (key, value) = match inner.split_once(':') {
        Some((key, value)) => (key, Some(value)),
        None => (inner, None),
    };
    let key = key.trim().to_lowercase();
    if key.is_empty() || key.contains(char::is_whitespace) {
        return None;
    }

    let value = value.map(|v| v.trim().trim_matches('"').to_lowercase());
    Some(Atom::Prop { key, value })
}

fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn tokens_of(text: &str) -> Vec<&str> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|token| !token.is_empty())
        .collect()
}

impl Parsed {
    /// True when the query holds nothing but plain words
    pub fn is_plain(&self) -> bool {
        self.groups.iter().all(|group| {
            group
                .iter()
                .all(|item| !item.negate && matches!(item.atom, Atom::Word { phrase: false, .. }))
        }) && self.groups.iter().all(|group| group.len() == 1)
    }

    /**
     * True when the query asks for a session agent by name: a property operator on `agent` with
     * that value, or a `path:` inside the agent's folder of the sessions source. A negated operator
     * counts too, since it then keeps the agent's docs out by itself
     **/
    pub fn names_agent(&self, name: &str) -> bool {
        let folder = format!("sessions/{name}");
        self.groups.iter().flatten().any(|item| match &item.atom {
            Atom::Prop { key, value } => key == "agent" && value.as_deref() == Some(name),
            Atom::Path(path) => {
                let path = path.trim_matches(|c| c == '"' || c == '(' || c == ')');
                path == folder || path.starts_with(&format!("{folder}/"))
            }
            _ => false,
        })
    }

    /// True when an operator asks for session reviews: their type, or a path with a `reviews` folder.
    /// A negated one asks for none, and `-path:` of one project's reviews says nothing of the others
    pub fn names_reviews(&self) -> bool {
        let mut asked = self.groups.iter().flatten().filter(|item| !item.negate);
        asked.any(|item| match &item.atom {
            Atom::Prop { key, value } => key == "type" && value.as_deref() == Some(REVIEW_TYPE),
            Atom::Path(path) => path
                .trim_matches(|c| c == '"' || c == '(' || c == ')')
                .split('/')
                .any(|part| part == "reviews"),
            _ => false,
        })
    }

    /// True when the query holds an operator or a negation, so it can run with no word
    pub fn narrows(&self) -> bool {
        self.groups
            .iter()
            .flatten()
            .any(|item| item.negate || item.atom.class() != Class::Word)
    }

    pub fn chips(&self) -> Vec<Chip> {
        self.groups
            .iter()
            .flatten()
            .filter_map(|item| {
                Some(Chip {
                    kind: item.atom.operator()?,
                    text: item.raw.clone(),
                    negated: item.negate,
                })
            })
            .collect()
    }

    /// The positive words, to embed and rerank by
    pub fn plain(&self) -> String {
        let mut words = Vec::new();
        for group in &self.groups {
            for item in group {
                if !item.negate
                    && let Atom::Word { text, .. } = &item.atom
                {
                    words.push(text.as_str());
                }
            }
        }
        words.join(" ")
    }

    /// An FTS5 expression, or an empty string when no word narrows the search. `min_len` drops
    /// a word the trigram index cannot hold
    pub fn fts(&self, min_len: usize) -> String {
        let mut parts = Vec::new();
        for group in &self.groups {
            let alts: Vec<Option<String>> = group
                .iter()
                .filter(|item| !item.negate)
                .filter_map(|item| match &item.atom {
                    Atom::Word { text, phrase } => Some(word_expr(
                        text,
                        if *phrase { Words::Phrase } else { Words::Each },
                        min_len,
                    )),
                    Atom::Line(v) | Atom::Task(_, v) if group.len() == 1 => {
                        Some(word_expr(v, Words::Each, min_len))
                    }
                    _ => None,
                })
                .collect();
            // One alternative the index cannot hold would narrow an OR, so the group is left out
            if alts.is_empty() || alts.iter().any(Option::is_none) {
                continue;
            }

            let alts: Vec<String> = alts.into_iter().flatten().collect();
            if alts.len() == 1 {
                parts.push(alts.into_iter().next().unwrap_or_default());
            } else {
                parts.push(format!("({})", alts.join(" OR ")));
            }
        }
        parts.join(" AND ")
    }

    /// True when a chunk must pass `keeps` or the query has no word to rank by
    pub fn checks_chunks(&self) -> bool {
        self.groups.iter().any(|group| {
            group.iter().any(|item| {
                item.atom.class() == Class::Chunk
                    || (item.negate && item.atom.class() == Class::Word)
            })
        })
    }

    pub fn doc_filter(&self) -> DocFilter {
        let mut out = DocFilter::default();
        for group in &self.groups {
            if group[0].atom.class() != Class::Doc {
                continue;
            }

            let mut alts = Vec::new();
            for item in group {
                let (sql, args) = doc_sql(&item.atom);
                alts.push(if item.negate {
                    format!("NOT ({sql})")
                } else {
                    sql
                });
                out.args.extend(args);
            }
            let _ = write!(out.clauses, " AND ({})", alts.join(" OR "));
        }
        out
    }

    /// Whether one chunk passes the line, section, task and negated word checks
    pub fn keeps(&self, heading: Option<&str>, text: &str) -> bool {
        let lower = text.to_lowercase();
        let mut musts: Vec<String> = Vec::new();
        for group in &self.groups {
            if let [item] = group.as_slice()
                && let Atom::Word { text, .. } = &item.atom
            {
                if item.negate {
                    if lower.contains(&text.to_lowercase()) {
                        return false;
                    }
                } else {
                    musts.push(text.to_lowercase());
                }
            }
        }

        for group in &self.groups {
            if group[0].atom.class() != Class::Chunk {
                continue;
            }

            let pass = group.iter().any(|item| {
                let found = match &item.atom {
                    Atom::Line(v) => line_matches(&lower, v),
                    Atom::Section(v) => section_matches(heading, text, v, &musts),
                    Atom::Task(kind, v) => task_matches(&lower, *kind, v),
                    _ => true,
                };
                found != item.negate
            });
            if !pass {
                return false;
            }
        }
        true
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Words {
    /// The tokens in order, as one quoted phrase
    Phrase,
    /// Each token on its own
    Each,
}

fn word_expr(text: &str, words: Words, min_len: usize) -> Option<String> {
    let tokens = tokens_of(text);
    if tokens.is_empty() {
        return None;
    }

    if min_len > 1 && tokens.iter().map(|t| t.chars().count()).sum::<usize>() < min_len {
        return None;
    }

    // Bare words keep the old reading: each token on its own
    let quote = |t: &str| format!("\"{t}\"");
    if words == Words::Phrase {
        return Some(quote(&tokens.join(" ")));
    }

    let kept: Vec<&&str> = tokens
        .iter()
        .filter(|t| t.chars().count() >= min_len)
        .collect();
    if kept.is_empty() {
        return None;
    }

    let joined = kept
        .iter()
        .map(|t| quote(t))
        .collect::<Vec<_>>()
        .join(" AND ");
    Some(if kept.len() > 1 {
        format!("({joined})")
    } else {
        joined
    })
}

fn doc_sql(atom: &Atom) -> (String, Vec<String>) {
    match atom {
        Atom::Path(v) => ("instr(lower(d.path), ?) > 0".into(), vec![v.clone()]),
        Atom::File(v) => (
            "instr(lower(replace(d.path, rtrim(d.path, replace(d.path, '/', '')), '')), ?) > 0"
                .into(),
            vec![v.clone()],
        ),
        Atom::Tag(v) => (
            "EXISTS (SELECT 1 FROM doc_tags t WHERE t.doc_id = d.id \
             AND (t.tag = ? OR t.tag LIKE ? ESCAPE '\\'))"
                .into(),
            vec![v.clone(), format!("{}/%", like_escape(v))],
        ),
        Atom::Prop { key, value: None } => (
            "EXISTS (SELECT 1 FROM doc_props p WHERE p.doc_id = d.id AND p.key = ?)".into(),
            vec![key.clone()],
        ),
        Atom::Prop {
            key,
            value: Some(value),
        } => (
            "EXISTS (SELECT 1 FROM doc_props p WHERE p.doc_id = d.id AND p.key = ? AND p.value = ?)"
                .into(),
            vec![key.clone(), value.clone()],
        ),
        _ => ("1".into(), Vec::new()),
    }
}

fn words(value: &str) -> Vec<&str> {
    value.split_whitespace().collect()
}

/// Every word on one line
fn line_matches(lower: &str, value: &str) -> bool {
    let want = words(value);
    lower
        .lines()
        .any(|line| want.iter().all(|word| line.contains(word)))
}

/// A task line is `- [ ] text` or `- [x] text`, with `*`, `+` or `1.` as the marker
fn task_matches(lower: &str, kind: TaskKind, value: &str) -> bool {
    let want = words(value);
    lower.lines().any(|line| {
        let Some((mark, text)) = task_line(line) else {
            return false;
        };
        let state = match kind {
            TaskKind::Any => true,
            TaskKind::Todo => mark == ' ',
            TaskKind::Done => mark == 'x',
        };
        state && want.iter().all(|word| text.contains(word))
    })
}

fn task_line(line: &str) -> Option<(char, &str)> {
    let rest = line.trim_start();
    let rest = if let Some(rest) = rest.strip_prefix(['-', '*', '+']) {
        rest
    } else {
        let digits = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        digits
            .strip_prefix('.')
            .filter(|_| digits.len() < rest.len())?
    };
    let rest = rest.strip_prefix(' ')?.trim_start();
    let mut chars = rest.chars();
    (chars.next()? == '[').then_some(())?;
    let mark = chars.next()?;
    (chars.next()? == ']').then_some(())?;
    Some((mark, chars.as_str().trim()))
}

/// Whether one section of the chunk has the name in its heading path and every word in its text.
/// A chunk can start in one section and end in another, so the headings inside it split it
fn section_matches(heading: Option<&str>, text: &str, name: &str, musts: &[String]) -> bool {
    // The levels of the heading the chunk starts under are not stored, so they count 1, 2, 3
    let mut stack: Vec<(usize, String)> = heading
        .map(|h| {
            h.split(" / ")
                .enumerate()
                .map(|(at, part)| (at + 1, part.to_lowercase()))
                .collect()
        })
        .unwrap_or_default();
    let mut region = String::new();
    let mut fenced = false;
    let ok = |stack: &[(usize, String)], region: &str| {
        stack.iter().any(|(_, part)| part.contains(name))
            && musts.iter().all(|word| region.contains(word.as_str()))
    };

    for (_, line, _) in lines_with_offsets(text) {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
        }

        if !fenced {
            let level = trimmed.chars().take_while(|c| *c == '#').count();
            if (1..=6).contains(&level) && trimmed[level..].starts_with(' ') {
                if ok(&stack, &region) {
                    return true;
                }

                region.clear();
                while stack.last().is_some_and(|(last, _)| *last >= level) {
                    stack.pop();
                }
                let title = trimmed[level..].trim().trim_end_matches('#').trim();
                stack.push((level, title.to_lowercase()));
                continue;
            }
        }
        region.push_str(&line.to_lowercase());
        region.push('\n');
    }
    ok(&stack, &region)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(query: &str) -> Vec<(&'static str, String, bool)> {
        parse(query)
            .chips()
            .into_iter()
            .map(|chip| (chip.kind, chip.text, chip.negated))
            .collect()
    }

    #[test]
    fn operators_split_from_the_words() {
        let parsed = parse("tag:work path:projects/ deploy");
        assert_eq!(parsed.plain(), "deploy");
        assert_eq!(parsed.fts(1), "\"deploy\"");
        let filter = parsed.doc_filter();
        assert_eq!(filter.args, ["work", "work/%", "projects/"]);
        assert!(filter.clauses.starts_with(" AND ("));
    }

    #[test]
    fn every_operator_form_is_recognized() {
        assert_eq!(
            kinds(
                r#"-[status:done] [due] section:"Next steps" line:(a b) task-todo:x file:a.md -tag:#x"#
            ),
            [
                ("property", "-[status:done]".into(), true),
                ("property", "[due]".into(), false),
                ("section", r#"section:"Next steps""#.into(), false),
                ("line", "line:(a b)".into(), false),
                ("task-todo", "task-todo:x".into(), false),
                ("file", "file:a.md".into(), false),
                ("tag", "-tag:#x".into(), true),
            ]
        );
    }

    #[test]
    fn an_unknown_operator_is_plain_text() {
        let parsed = parse("foo:bar [broken tag:");
        assert_eq!(parsed.chips(), Vec::<Chip>::new());
        assert_eq!(
            parsed.fts(1),
            "(\"foo\" AND \"bar\") AND \"broken\" AND \"tag\""
        );
    }

    #[test]
    fn or_joins_words_and_quotes_make_a_phrase() {
        let parsed = parse(r#"cat OR dog "to do""#);
        assert_eq!(parsed.fts(1), "(\"cat\" OR \"dog\") AND \"to do\"");
        assert!(parse("plain words").is_plain());
        assert!(!parse("a OR b").is_plain());
    }

    #[test]
    fn a_negated_word_and_a_hyphen_inside_a_word() {
        let parsed = parse("-draft well-known - x");
        assert!(!parsed.keeps(None, "a draft of it"));
        assert!(parsed.keeps(None, "well-known thing"));
        assert_eq!(parsed.plain(), "well-known - x");
    }

    #[test]
    fn line_and_task_check_one_line() {
        let text = "- [ ] buy milk\n- [x] ship brain\nbuy bread, milk later";
        assert!(parse("line:(buy milk)").keeps(None, text));
        assert!(!parse("line:(milk ship)").keeps(None, text));
        assert!(parse("task-todo:milk").keeps(None, text));
        assert!(!parse("task-todo:ship").keeps(None, text));
        assert!(parse("task-done:ship").keeps(None, text));
        assert!(!parse("task-done:bread").keeps(None, text));
        assert!(parse("task:").keeps(None, text));
        assert!(!parse("task:").keeps(None, "just text"));
    }

    #[test]
    fn a_section_holds_both_words_only_inside_it() {
        let text = "## Intro\nbrain here\n## Next steps\nship it\n## Later\nbrain again";
        assert!(parse(r#"section:"Next steps" ship"#).keeps(None, text));
        assert!(!parse(r#"section:"Next steps" brain"#).keeps(None, text));
        assert!(parse(r#"section:"Next steps" ship"#).keeps(Some("Plan / Next steps"), "ship it"));
        assert!(!parse(r#"section:"Next steps" ship"#).keeps(Some("Plan / Intro"), "ship it"));
    }
}
