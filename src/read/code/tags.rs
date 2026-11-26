use std::collections::HashSet;
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow};
use streaming_iterator::StreamingIterator;
use tree_sitter::{Language, Parser, Query, QueryCursor};

/// A signature line longer than this is cut, since it only has to remind a reader of the shape
const SIG_CHARS: usize = 200;

/// A language is its grammar and a `tags.scm` query, so adding one takes a variant and its two parts
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lang {
    Rust,
    TypeScript,
    Tsx,
    JavaScript,
    Python,
    Solidity,
    Bash,
}

const LANGS: [Lang; 7] = [
    Lang::Rust,
    Lang::TypeScript,
    Lang::Tsx,
    Lang::JavaScript,
    Lang::Python,
    Lang::Solidity,
    Lang::Bash,
];

impl Lang {
    /// The language of a path by its extension, or None for a file the index skips
    pub fn of(path: &str) -> Option<Self> {
        let ext = path.rsplit_once('.')?.1;
        Some(match ext {
            "rs" => Self::Rust,
            "ts" | "mts" | "cts" => Self::TypeScript,
            "tsx" => Self::Tsx,
            "js" | "jsx" | "mjs" | "cjs" => Self::JavaScript,
            "py" | "pyi" => Self::Python,
            "sol" => Self::Solidity,
            "sh" | "bash" => Self::Bash,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::TypeScript => "typescript",
            Self::Tsx => "tsx",
            Self::JavaScript => "javascript",
            Self::Python => "python",
            Self::Solidity => "solidity",
            Self::Bash => "bash",
        }
    }

    fn grammar(self) -> Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            // JavaScript has no type syntax to misread, and TSX also parses its JSX
            Self::Tsx | Self::JavaScript => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::Solidity => tree_sitter_solidity::LANGUAGE.into(),
            Self::Bash => tree_sitter_bash::LANGUAGE.into(),
        }
    }

    fn tags(self) -> String {
        match self {
            Self::Rust => format!(
                "{}\n{}",
                tree_sitter_rust::TAGS_QUERY,
                include_str!("rust.scm")
            ),
            Self::TypeScript | Self::Tsx | Self::JavaScript => format!(
                "{}\n{}",
                tree_sitter_typescript::TAGS_QUERY,
                include_str!("typescript.scm")
            ),
            Self::Python => tree_sitter_python::TAGS_QUERY.to_string(),
            Self::Solidity => tree_sitter_solidity::TAGS_QUERY.to_string(),
            Self::Bash => include_str!("bash.scm").to_string(),
        }
    }

    /// The compiled query, built once per process
    fn query(self) -> Result<&'static Query> {
        static QUERIES: OnceLock<Vec<Result<Query, String>>> = OnceLock::new();
        let queries = QUERIES.get_or_init(|| {
            LANGS
                .iter()
                .map(|lang| {
                    Query::new(&lang.grammar(), &lang.tags())
                        .map_err(|err| format!("{} tags query: {err}", lang.name()))
                })
                .collect()
        });
        let index = LANGS
            .iter()
            .position(|lang| *lang == self)
            .context("language without a query")?;
        queries[index].as_ref().map_err(|err| anyhow!("{err}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    Def,
    Ref,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Self::Def => "def",
            Self::Ref => "ref",
        }
    }
}

/// One definition or reference. Lines count from 1, and a reference spans its one line
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub role: Role,
    pub kind: String,
    pub name: String,
    pub line: u32,
    pub end_line: u32,
    /// The first line of a definition, empty for a reference
    pub sig: String,
}

/// The nodes that hold the name of a call through a value in Rust, TypeScript and Python
const DOTTED: [&str; 3] = ["field_expression", "member_expression", "attribute"];

/// The definitions and references in one file, in source order
pub fn extract(lang: Lang, source: &[u8]) -> Result<Vec<Tag>> {
    let query = lang.query()?;
    let mut parser = Parser::new();
    parser
        .set_language(&lang.grammar())
        .with_context(|| format!("load the {} grammar", lang.name()))?;
    let tree = parser
        .parse(source, None)
        .with_context(|| format!("parse {}", lang.name()))?;
    let names = query.capture_names();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(query, tree.root_node(), source);
    let mut tags = Vec::new();
    // Patterns overlap, as a Rust method is also a function, so the first match of a spot wins
    let mut seen = HashSet::new();
    // A type reference pattern also matches the name of the type's own definition
    let mut def_names = HashSet::new();
    let mut ref_names = Vec::new();
    while let Some(found) = matches.next() {
        let mut name = None;
        let mut whole = None;
        for capture in found.captures() {
            let capture_name = names[usize::try_from(capture.index)?];
            if capture_name == "name" {
                name = Some(capture.node);
            } else if let Some((role, kind)) = role_of(capture_name) {
                whole = Some((role, kind, capture.node));
            }
        }
        let (Some(name), Some((role, kind, node))) = (name, whole) else {
            continue;
        };
        let Ok(text) = name.utf8_text(source) else {
            continue;
        };
        let line = line_of(name.start_position().row);
        if !seen.insert((role, text.to_string(), line)) {
            continue;
        }

        match role {
            Role::Def => def_names.insert(name.start_byte()),
            Role::Ref => {
                ref_names.push(name.start_byte());
                true
            }
        };

        // A call through a value, such as `v.push()`, names a method and never a free function
        let dotted = role == Role::Ref
            && kind == "call"
            && name
                .parent()
                .is_some_and(|parent| DOTTED.contains(&parent.kind()));
        let kind = if dotted { "method" } else { kind };
        let (end_line, sig) = match role {
            Role::Def => (
                line_of(node.end_position().row),
                signature(&source[node.start_byte()..node.end_byte()]),
            ),
            Role::Ref => (line, String::new()),
        };
        tags.push(Tag {
            role,
            kind: kind.to_string(),
            name: text.to_string(),
            line,
            end_line,
            sig,
        });
    }
    let mut refs = ref_names.into_iter();
    tags.retain(|tag| {
        tag.role == Role::Def || refs.next().is_none_or(|start| !def_names.contains(&start))
    });
    Ok(tags)
}

fn role_of(capture: &str) -> Option<(Role, &str)> {
    if let Some(kind) = capture.strip_prefix("definition.") {
        return Some((Role::Def, kind));
    }

    capture
        .strip_prefix("reference.")
        .map(|kind| (Role::Ref, kind))
}

fn line_of(row: usize) -> u32 {
    u32::try_from(row).map_or(u32::MAX, |row| row.saturating_add(1))
}

fn signature(node: &[u8]) -> String {
    let text = String::from_utf8_lossy(node);
    let first = text.lines().next().unwrap_or_default().trim();
    first.chars().take(SIG_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defs(lang: Lang, source: &str) -> Vec<(String, String, u32)> {
        extract(lang, source.as_bytes())
            .expect("extract")
            .into_iter()
            .filter(|tag| tag.role == Role::Def)
            .map(|tag| (tag.kind, tag.name, tag.line))
            .collect()
    }

    fn refs(lang: Lang, source: &str) -> Vec<String> {
        extract(lang, source.as_bytes())
            .expect("extract")
            .into_iter()
            .filter(|tag| tag.role == Role::Ref)
            .map(|tag| tag.name)
            .collect()
    }

    #[test]
    fn every_language_query_compiles() {
        for lang in LANGS {
            assert!(
                lang.query().is_ok(),
                "{}: {:?}",
                lang.name(),
                lang.query().err()
            );
        }
    }

    #[test]
    fn rust_finds_definitions_once_with_their_signature_and_calls() {
        let source = "struct Point { x: i32 }\n\nimpl Point {\n    fn norm(&self) -> i32 {\n        helper(self.x)\n    }\n}\n\nfn helper(x: i32) -> i32 { x }\n";
        assert_eq!(
            defs(Lang::Rust, source),
            vec![
                ("class".into(), "Point".into(), 1),
                ("method".into(), "norm".into(), 4),
                ("function".into(), "helper".into(), 9),
            ],
            "a method is reported once, as a method"
        );
        let tags = extract(Lang::Rust, source.as_bytes()).expect("extract");
        let norm = tags.iter().find(|tag| tag.name == "norm").expect("norm");
        assert_eq!(norm.sig, "fn norm(&self) -> i32 {", "signature line");
        assert_eq!(norm.end_line, 6, "a definition spans its body");
        assert!(
            refs(Lang::Rust, source).contains(&"helper".to_string()),
            "call"
        );
    }

    #[test]
    fn rust_types_and_call_paths_are_references_and_a_definition_is_not() {
        let source = "pub struct Writer;\n\nfn open(config: &Config) -> Writer {\n    db::spawn(Writer::new())\n}\n";
        let tags = extract(Lang::Rust, source.as_bytes()).expect("extract");
        let refs: Vec<(&str, u32)> = tags
            .iter()
            .filter(|tag| tag.role == Role::Ref)
            .map(|tag| (tag.name.as_str(), tag.line))
            .collect();
        for found in [("Config", 3), ("Writer", 3), ("db", 4), ("Writer", 4)] {
            assert!(refs.contains(&found), "{found:?} in {refs:?}");
        }
        assert!(
            !refs.contains(&("Writer", 1)),
            "the struct's own name is a definition only: {refs:?}"
        );
        let dotted = extract(
            Lang::Rust,
            b"fn f(v: Vec<u8>) {\n    v.push(1);\n    push(2);\n}\n",
        )
        .expect("extract");
        let kinds: Vec<(&str, u32)> = dotted
            .iter()
            .filter(|tag| tag.name == "push")
            .map(|tag| (tag.kind.as_str(), tag.line))
            .collect();
        assert_eq!(
            kinds,
            vec![("method", 2), ("call", 3)],
            "a call through a value"
        );
    }

    #[test]
    fn typescript_tsx_javascript_python_solidity_and_bash_find_definitions_and_calls() {
        let ts = "export function load(id: string) { return fetchIt(id); }\nclass Store { save() {} }\nconst run = () => load('x');\ninterface Shape { area(): number }\n";
        let names: Vec<String> = defs(Lang::TypeScript, ts)
            .into_iter()
            .map(|d| d.1)
            .collect();
        for name in ["load", "Store", "save", "run", "Shape"] {
            assert!(names.contains(&name.to_string()), "ts {name} in {names:?}");
        }
        assert!(
            refs(Lang::TypeScript, ts).contains(&"fetchIt".to_string()),
            "ts call"
        );

        let tsx = "export function View() { return <div>{render()}</div>; }\n";
        assert_eq!(defs(Lang::Tsx, tsx)[0].1, "View", "tsx function");
        assert!(
            refs(Lang::Tsx, tsx).contains(&"render".to_string()),
            "tsx call"
        );

        let js = "export function mount(el) { return <App />; }\nconst start = () => mount(root());\nclass Api { get() {} }\n";
        let names: Vec<String> = defs(Lang::JavaScript, js)
            .into_iter()
            .map(|d| d.1)
            .collect();
        for name in ["mount", "start", "Api", "get"] {
            assert!(names.contains(&name.to_string()), "js {name} in {names:?}");
        }
        assert!(
            refs(Lang::JavaScript, js).contains(&"root".to_string()),
            "js call"
        );

        let py = "class Cart:\n    def total(self):\n        return compute(self)\n";
        let names: Vec<String> = defs(Lang::Python, py).into_iter().map(|d| d.1).collect();
        assert_eq!(names, vec!["Cart", "total"], "python");
        assert_eq!(refs(Lang::Python, py), vec!["compute"], "python call");

        let sol = "contract Vault {\n  function deposit() public { _mint(); }\n}\n";
        let names: Vec<String> = defs(Lang::Solidity, sol).into_iter().map(|d| d.1).collect();
        assert!(names.contains(&"Vault".to_string()), "solidity contract");
        assert!(names.contains(&"deposit".to_string()), "solidity function");

        let sh = "build() {\n  cargo build\n}\nbuild\n";
        assert_eq!(
            defs(Lang::Bash, sh),
            vec![("function".into(), "build".into(), 1)],
            "bash"
        );
        assert!(
            refs(Lang::Bash, sh).contains(&"build".to_string()),
            "bash call"
        );
    }

    #[test]
    fn languages_come_from_the_extension() {
        assert_eq!(Lang::of("src/main.rs"), Some(Lang::Rust), "rust");
        assert_eq!(Lang::of("a/b.tsx"), Some(Lang::Tsx), "tsx");
        assert_eq!(Lang::of("a/b.jsx"), Some(Lang::JavaScript), "jsx");
        assert_eq!(Lang::of("a/b.mjs"), Some(Lang::JavaScript), "mjs");
        assert_eq!(Lang::of("Cargo.lock"), None, "a lockfile is never indexed");
        assert_eq!(Lang::of("README"), None, "no extension");
    }
}
