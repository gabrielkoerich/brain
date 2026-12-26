use serde_yaml::Value;

use crate::config::Scope;
use crate::text::props;

/// The scope of a block that names one brain cannot read. It is no exact name, so it only narrows
const UNREAD: &str = "scope: unread";
/// The same, for a block that says `finance` somewhere
pub(crate) const UNREAD_FINANCE: &str = "scope: unread, finance";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Frontmatter {
    pub title: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub doc_type: Option<String>,
    pub scope: Option<String>,
    pub project: Option<String>,
    pub status: Option<String>,
    pub supersedes: Vec<String>,
    pub source: Option<String>,
    pub agent: Option<String>,
    pub created: Option<String>,
    pub updated: Option<String>,
    pub date: Option<String>,
    pub expires: Option<String>,
    pub pinned: Option<bool>,
    pub stale_since: Option<String>,
    pub status_at: Option<String>,
    pub always: Option<bool>,
    pub tags: Vec<String>,
    pub topic: Option<String>,
    pub labeled_by: Option<String>,
    pub aliases: Vec<String>,
    /// The whole mapping as JSON, for typed properties
    pub mapping: serde_json::Map<String, serde_json::Value>,
    pub warning: Option<String>,
    /// Every top level key with a scalar or list value, key and value in lower case
    pub props: Vec<(String, String)>,
}

pub(crate) fn upsert_fields(content: &str, fields: &[(&str, &str)]) -> String {
    let rendered: Vec<(&str, String)> = fields
        .iter()
        .map(|(key, value)| (*key, yaml_scalar(value)))
        .collect();
    upsert_rendered(content, &rendered)
}

/// Like `upsert_fields`, with each value already written as YAML, such as a `yaml_list`
pub(crate) fn upsert_rendered(content: &str, fields: &[(&str, String)]) -> String {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let Some(after_open) = strip_open_fence(content) else {
        return with_new_frontmatter(content, fields);
    };
    let Some((yaml, _)) = find_closing_fence(after_open) else {
        return with_new_frontmatter(content, fields);
    };
    let yaml_start = content.len() - after_open.len();
    let yaml_end = yaml_start + yaml.len();
    let new_yaml = upsert_yaml(yaml, fields);
    let mut out = String::with_capacity(content.len() + 128);
    out.push_str(&content[..yaml_start]);
    out.push_str(&new_yaml);
    if !new_yaml.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&content[yaml_end..]);
    out
}

/// The scope and the always-rule a damaged block names, for a note that gets a new block above it.
/// The scope keeps its wrong spelling, so the owner still sees it and it still only narrows
pub(crate) fn carried(content: &str) -> Vec<(&'static str, String)> {
    let fm = split_and_parse(content).0;
    let mut out = Vec::new();
    if fm.warning.is_some() {
        out.extend(fm.scope.map(|scope| ("scope", yaml_scalar(&scope))));
        out.extend(fm.always.map(|always| ("always", always.to_string())));
    }
    out
}

fn with_new_frontmatter(content: &str, fields: &[(&str, String)]) -> String {
    let mut out = String::from("---\n");
    let mut kept = carried(content);
    kept.retain(|(key, _)| fields.iter().all(|(set, _)| set != key));
    for (key, value) in kept.iter().chain(fields) {
        out.push_str(key);
        out.push_str(": ");
        out.push_str(value);
        out.push('\n');
    }
    out.push_str("---\n");
    if !content.is_empty() && !content.starts_with('\n') {
        out.push('\n');
    }
    out.push_str(content);
    out
}

fn upsert_yaml(yaml: &str, fields: &[(&str, String)]) -> String {
    let mut lines: Vec<String> = yaml.split_inclusive('\n').map(str::to_string).collect();
    if lines.len() == 1 && lines[0].is_empty() {
        lines.clear();
    }
    for (key, value) in fields {
        let rendered = format!("{key}: {value}\n");
        if let Some(line) = lines.iter_mut().find(|line| is_top_level_key(line, key)) {
            let newline = if line.ends_with('\n') { "\n" } else { "" };
            *line = format!("{}{newline}", rendered.trim_end_matches('\n'));
        } else {
            if let Some(last) = lines.last_mut()
                && !last.ends_with('\n')
            {
                last.push('\n');
            }
            lines.push(rendered);
        }
    }
    lines.concat()
}

fn is_top_level_key(line: &str, key: &str) -> bool {
    let line = line.trim_end_matches(['\n', '\r']);
    if line.starts_with(' ') || line.starts_with('\t') {
        return false;
    }
    line == key || line.starts_with(&format!("{key}:"))
}

pub(crate) fn yaml_list(items: &[String]) -> String {
    let items: Vec<String> = items.iter().map(|item| yaml_scalar(item)).collect();
    format!("[{}]", items.join(", "))
}

pub(crate) fn yaml_scalar(value: &str) -> String {
    if value.is_empty()
        || value
            .bytes()
            .any(|b| !b.is_ascii_alphanumeric() && !matches!(b, b'-' | b'_' | b'.' | b'/'))
    {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        value.to_string()
    }
}

pub(crate) fn split_and_parse(content: &str) -> (Frontmatter, String) {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let (mut fm, body) = split_frontmatter(content);
    if fm.date.is_none() {
        fm.date = extract_body_date(&body);
    }
    (fm, body)
}

fn split_frontmatter(content: &str) -> (Frontmatter, String) {
    let Some(after_open) = strip_open_fence(content) else {
        let mut fm = damaged(damaged_block(content).unwrap_or_default());
        if fm.scope.is_some() || fm.always.is_some() {
            fm.warning = Some("frontmatter fence is damaged".to_string());
        }
        return (fm, content.to_string());
    };

    let Some((yaml, body)) = find_closing_fence(after_open) else {
        return (
            Frontmatter {
                warning: Some("frontmatter block is not closed".to_string()),
                ..damaged(damaged_block(content).unwrap_or(after_open))
            },
            content.to_string(),
        );
    };

    match parse_yaml(yaml) {
        Ok(mut fm) => {
            fm.scope = fm.scope.map(|named| known_or_unread(named, yaml));
            (fm, body.to_string())
        }
        Err(message) => (
            Frontmatter {
                warning: Some(message),
                ..damaged(yaml)
            },
            body.to_string(),
        ),
    }
}

/// A line of dashes alone, as a fence with a dash too many or a space after it
fn is_rule(line: &str) -> bool {
    let line = line.trim();
    line.chars().count() > 1
        && line
            .chars()
            .all(|c| matches!(c, '-' | '\u{2013}' | '\u{2014}'))
}

/// The key and the value of a `key: value` line, however it is indented, quoted or opened
fn key_value(line: &str) -> Option<(String, &str)> {
    let (key, value) = line.split_once([':', '='])?;
    let key = key.trim_matches(|c: char| !c.is_alphanumeric());
    let word = key
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c == '-');
    (word && !key.is_empty()).then_some((key.to_lowercase(), value))
}

/**
 * The lines that were meant as frontmatter when the fences do not say so: the text after a line of
 * dashes up to the next one, or `key: value` lines at the top that end at one. A text that opens
 * with a rule and has no other gives all of it, so a scope in it is seen however far down it is
 **/
fn damaged_block(content: &str) -> Option<&str> {
    let content = content.trim_start();
    let first = content.split_inclusive('\n').next()?;
    let fenced = is_rule(first);
    let block = if fenced {
        &content[first.len()..]
    } else {
        content
    };
    let mut end = 0;
    for line in block.split_inclusive('\n') {
        if is_rule(line) {
            return Some(&block[..end]);
        }
        if !fenced && key_value(line).is_none() && !line.trim_start().starts_with("- ") {
            return None;
        }
        end += line.len();
    }
    fenced.then_some(block)
}

/// A scope brain knows in some case, or names nothing, stays. Any other one becomes `UNREAD`
fn known_or_unread(named: String, block: &str) -> String {
    if named.trim().is_empty() || Scope::parse_loose(&named).is_some() {
        return named;
    }

    let finance = block
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| word.eq_ignore_ascii_case("finance"));
    if finance { UNREAD_FINANCE } else { UNREAD }.to_string()
}

/// What follows the word `scope` when a line starts with it, however it is indented, quoted or opened
fn after_scope(line: &str) -> Option<&str> {
    let line = line.trim_start_matches(|c: char| !c.is_alphanumeric());
    let (word, rest) = line.split_at_checked("scope".len())?;
    let ends = !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_' || c == '-');
    (word.eq_ignore_ascii_case("scope") && ends)
        .then(|| rest.trim().trim_start_matches([':', '=']).trim())
}

/**
 * What a block that is no YAML still says of who may read the note and of the always-rule. Its scope
 * is read only from one line that holds one known name, with a key or the end of the block after it.
 * Any other line that starts with `scope` is `UNREAD`. The key stays on a scope that is read, so it
 * is never an exact name and only narrows
 **/
fn damaged(block: &str) -> Frontmatter {
    let mut fm = Frontmatter::default();
    let mut lines = block.lines().peekable();
    while let Some(line) = lines.next() {
        // A comment in YAML, and a heading in a note that opens with a rule
        if line.trim_start().starts_with('#') {
            continue;
        }

        let (key, value) = key_value(line).unwrap_or_default();
        let named = if key == "scope" {
            Some(value.trim())
        } else {
            after_scope(line)
        };
        // A later line never takes away a private scope that was read
        let private = fm.scope.as_deref().and_then(Scope::parse_loose);
        let private = matches!(private, Some(Scope::Personal | Scope::Finance));
        if let Some(value) = named.filter(|_| !private) {
            let ends = lines.peek().is_none_or(|next| {
                next.starts_with(char::is_alphanumeric) && key_value(next).is_some()
            });
            fm.scope = Some(if ends && fm.scope.is_none() {
                format!("scope: {value}")
            } else {
                UNREAD.to_string()
            });
        }
        let flag = value.split('#').next().unwrap_or_default();
        if key == "always" && matches!(flag.trim(), "true" | "yes") {
            fm.always = Some(true);
        }
    }
    fm.scope = fm.scope.map(|named| known_or_unread(named, block));
    fm
}

/// The scope a mapping names. A key in another case or a value that is no string is never an exact
/// name, so it is kept with its key and only narrows
fn map_scope(value: &Value) -> Option<String> {
    match value.get("scope") {
        Some(Value::Null) => return None,
        Some(Value::String(_) | Value::Number(_) | Value::Bool(_)) => {
            return map_string(value, "scope");
        }
        _ => {}
    }

    let (_, named) = value.as_mapping()?.iter().find(|(key, _)| {
        key.as_str()
            .is_some_and(|key| key.trim().eq_ignore_ascii_case("scope"))
    })?;
    (!named.is_null()).then(|| format!("scope: {}", props::json_of(named)))
}

fn strip_open_fence(content: &str) -> Option<&str> {
    let rest = content.strip_prefix("---")?;
    if let Some(rest) = rest.strip_prefix("\r\n") {
        return Some(rest);
    }
    if let Some(rest) = rest.strip_prefix('\n') {
        return Some(rest);
    }
    None
}

/// YAML block and body, when the file has a closed frontmatter fence
pub(crate) fn split_raw(content: &str) -> Option<(&str, &str)> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let after = strip_open_fence(content)?;
    find_closing_fence(after)
}

/// The body of a file, without its frontmatter
pub(crate) fn body(content: &str) -> &str {
    split_raw(content).map_or(content, |(_, body)| body)
}

fn find_closing_fence(after_open: &str) -> Option<(&str, &str)> {
    let mut offset = 0;
    for line in after_open.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\n', '\r']);
        if trimmed == "---" || trimmed == "..." {
            let yaml = &after_open[..offset];
            let mut body = &after_open[offset + line.len()..];
            if let Some(rest) = body.strip_prefix('\n') {
                body = rest;
            } else if let Some(rest) = body.strip_prefix("\r\n") {
                body = rest;
            }
            return Some((yaml, body));
        }
        offset += line.len();
    }
    None
}

fn parse_yaml(yaml: &str) -> Result<Frontmatter, String> {
    let value: Value = match serde_yaml::from_str(yaml) {
        Ok(value) => value,
        Err(err) => return Err(format!("malformed frontmatter: {err}")),
    };

    match value {
        Value::Null => Ok(Frontmatter::default()),
        Value::Mapping(map) => Ok(fields_from_mapping(&Value::Mapping(map))),
        _ => Err("frontmatter is not a YAML mapping".to_string()),
    }
}

fn fields_from_mapping(value: &Value) -> Frontmatter {
    let mut fm = Frontmatter {
        title: map_string(value, "title"),
        name: map_string(value, "name"),
        description: map_string(value, "description"),
        doc_type: map_string(value, "type"),
        scope: map_scope(value),
        project: map_string(value, "project"),
        status: map_string(value, "status"),
        supersedes: map_strings(value, "supersedes"),
        source: map_string(value, "source"),
        agent: map_string(value, "agent"),
        created: map_string(value, "created"),
        updated: map_string(value, "updated"),
        date: map_string(value, "date"),
        expires: map_string(value, "expires"),
        pinned: map_bool(value, "pinned"),
        stale_since: map_string(value, "stale_since"),
        status_at: map_string(value, "status_at"),
        always: map_bool(value, "always"),
        tags: map_strings(value, "tags"),
        topic: map_string(value, "topic"),
        labeled_by: map_string(value, "labeled_by"),
        aliases: Vec::new(),
        mapping: match props::json_of(value) {
            serde_json::Value::Object(map) => map,
            _ => serde_json::Map::new(),
        },
        warning: None,
        props: map_props(value),
    };
    fm.aliases = props::aliases_of(&fm.mapping);

    if let Some(meta) = value.get("metadata") {
        if fm.doc_type.is_none() {
            fm.doc_type = map_string(meta, "type");
        }
        if fm.updated.is_none() {
            fm.updated = map_string(meta, "modified");
        }
        if fm.source.is_none() {
            fm.source = map_string(meta, "source");
        }
    }

    fm
}

fn map_props(value: &Value) -> Vec<(String, String)> {
    let Value::Mapping(map) = value else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (key, value) in map {
        let Some(key) = value_to_string(key) else {
            continue;
        };
        let key = key.to_lowercase();
        match value {
            Value::Sequence(items) => {
                for item in items {
                    if let Some(item) = value_to_string(item) {
                        out.push((key.clone(), item.to_lowercase()));
                    }
                }
            }
            Value::Null => out.push((key, String::new())),
            other => {
                if let Some(text) = value_to_string(other) {
                    out.push((key, text.to_lowercase()));
                }
            }
        }
    }
    out
}

fn map_string(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(value_to_string)
}

fn map_bool(value: &Value, key: &str) -> Option<bool> {
    match value.get(key)? {
        Value::Bool(flag) => Some(*flag),
        Value::String(s) => match s.as_str() {
            "true" | "yes" => Some(true),
            "false" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn map_strings(value: &Value, key: &str) -> Vec<String> {
    match value.get(key) {
        Some(Value::Sequence(items)) => items.iter().filter_map(value_to_string).collect(),
        Some(Value::String(s)) => s
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(ToString::to_string)
            .collect(),
        Some(other) => value_to_string(other).into_iter().collect(),
        None => Vec::new(),
    }
}

fn value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

pub(crate) fn extract_body_date(body: &str) -> Option<String> {
    for line in body.lines().take(20) {
        let lower = line.to_ascii_lowercase();
        let Some(idx) = lower.find("date:") else {
            continue;
        };
        let after = line[idx + "date:".len()..].trim().trim_matches('*').trim();
        if let Some(date) = take_iso_date(after) {
            return Some(date);
        }
    }
    None
}

fn take_iso_date(s: &str) -> Option<String> {
    let mut chars = s.chars();
    let mut out = String::new();
    for _ in 0..10 {
        let ch = chars.next()?;
        out.push(ch);
    }
    if out.len() == 10
        && out.as_bytes()[4] == b'-'
        && out.as_bytes()[7] == b'-'
        && out.bytes().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                true
            } else {
                b.is_ascii_digit()
            }
        })
    {
        Some(out)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;

    use super::*;
    use crate::testing::NO_WAIT;

    #[test]
    fn a_comment_in_broken_frontmatter_names_no_scope() {
        for text in [
            "---\n\n# Meeting\n\n## Scope\n\nThe finance page\n\n---\n\nmore\n",
            "---\n\n# Meeting\n\n## Scope\n\nThe finance page\n",
            "---\ntitle: [\n# scope: personal\n---\n",
        ] {
            assert_eq!(split_and_parse(text).0.scope, None, "{text}");
        }
        let named = "---\n# mine\nscope: personal\ntitle: [\n---\n";
        assert!(split_and_parse(named).0.scope.is_some());
    }

    #[test]
    fn a_long_note_of_scope_lines_with_no_closing_fence_is_read_in_one_pass() {
        let (done, read) = mpsc::channel();
        thread::spawn(move || {
            let text = format!("---\n\n{}", "scope of a line\n".repeat(100_000));
            let _ = done.send(split_and_parse(&text).0.scope);
        });
        let scope = read.recv_timeout(NO_WAIT).expect("the scan is quadratic");
        assert_eq!(scope.as_deref(), Some(UNREAD));
    }

    #[test]
    fn unclosed_frontmatter_keeps_the_whole_file() {
        let content = "---\ntitle: still open\n\n# Body\n";
        let (fm, body) = split_and_parse(content);
        assert!(fm.warning.as_ref().unwrap().contains("not closed"));
        assert_eq!(body, content);
        assert!(fm.title.is_none());
    }

    #[test]
    fn invalid_yaml_indexes_the_body() {
        let content = "---\ntitle: [unterminated\n---\n\n# Still here\n";
        let (fm, body) = split_and_parse(content);
        assert!(fm.warning.as_ref().unwrap().contains("malformed"));
        assert!(body.contains("# Still here"));
        assert!(!body.contains("unterminated"));
    }

    #[test]
    fn extracts_date_from_body_when_missing() {
        let body = "# Note\n\n**Date:** 2026-05-16\n";
        assert_eq!(extract_body_date(body).as_deref(), Some("2026-05-16"));
    }

    #[test]
    fn upsert_fields_adds_keys_and_keeps_the_body() {
        let content = "---\nname: rule\nmetadata:\n  type: feedback\n---\n\nSee [[other]].\n";
        let out = upsert_fields(
            content,
            &[
                ("scope", "project"),
                ("project", "webapp"),
                ("source", "claude:memory/dir/rule.md"),
                ("agent", "claude"),
            ],
        );
        assert!(out.contains("name: rule\n"));
        assert!(out.contains("  type: feedback\n"));
        assert!(out.contains("scope: project\n"));
        assert!(out.contains("project: webapp\n"));
        assert!(out.contains("source: \"claude:memory/dir/rule.md\"\n"));
        assert!(out.contains("agent: claude\n"));
        assert!(out.ends_with("See [[other]].\n"));
        let after = out.splitn(3, "---").nth(2).unwrap();
        assert_eq!(after, "\n\nSee [[other]].\n");
    }

    #[test]
    fn upsert_fields_replaces_top_level_keys_only() {
        let content = "---\nscope: global\nmetadata:\n  source: old\n---\n\nBody.\n";
        let out = upsert_fields(content, &[("scope", "project"), ("source", "claude:x")]);
        assert!(out.contains("scope: project\n"));
        assert!(out.contains("  source: old\n"));
        assert!(out.contains("source: \"claude:x\"\n"));
        assert!(out.contains("\n\nBody.\n"));
    }

    #[test]
    fn upsert_fields_wraps_a_file_with_no_frontmatter() {
        let out = upsert_fields("just a list\n", &[("agent", "claude")]);
        assert_eq!(out, "---\nagent: claude\n---\n\njust a list\n");
    }
}
