//! Typed frontmatter properties, tags and aliases. The files stay plain YAML, the types are
//! inferred from the values across the notes a viewer can read

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Map, Value};
use serde_yaml::Value as Yaml;

use crate::text::meta;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PropType {
    Text,
    List,
    Number,
    Checkbox,
    Date,
    Datetime,
    Tags,
}

impl PropType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::List => "list",
            Self::Number => "number",
            Self::Checkbox => "checkbox",
            Self::Date => "date",
            Self::Datetime => "datetime",
            Self::Tags => "tags",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "text" => Self::Text,
            "list" => Self::List,
            "number" => Self::Number,
            "checkbox" => Self::Checkbox,
            "date" => Self::Date,
            "datetime" => Self::Datetime,
            "tags" => Self::Tags,
            _ => return None,
        })
    }
}

/// The type of each frontmatter key
pub type Types = BTreeMap<String, PropType>;

/// What the index keeps of a note's frontmatter: the mapping as JSON and the aliases. Tags live
/// in `doc_tags`, see [`crate::text::meta`]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Props {
    pub json: String,
    pub aliases: Vec<String>,
}

impl Props {
    pub fn of(parsed: &crate::ParsedDoc) -> Self {
        Self {
            json: Value::Object(parsed.frontmatter.clone()).to_string(),
            aliases: parsed.aliases.clone(),
        }
    }
}

/// Writes the props of a doc in the caller's transaction
pub(crate) fn store(conn: &Connection, doc_id: i64, props: &Props) -> Result<()> {
    conn.execute(
        "UPDATE docs SET props = ?1, aliases = ?2 WHERE id = ?3",
        params![
            json_or_empty(&props.json),
            serde_json::to_string(&props.aliases)?,
            doc_id
        ],
    )?;
    Ok(())
}

pub(crate) fn json_or_empty(json: &str) -> &str {
    if json.is_empty() { "{}" } else { json }
}

/// A YAML value as JSON. Keys become strings and tags are dropped
pub fn json_of(value: &serde_yaml::Value) -> Value {
    match value {
        Yaml::Null => Value::Null,
        Yaml::Bool(flag) => Value::Bool(*flag),
        Yaml::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::from(i)
            } else if let Some(u) = n.as_u64() {
                Value::from(u)
            } else {
                n.as_f64()
                    .and_then(serde_json::Number::from_f64)
                    .map_or(Value::Null, Value::Number)
            }
        }
        Yaml::String(s) => Value::String(s.clone()),
        Yaml::Sequence(items) => Value::Array(items.iter().map(json_of).collect()),
        Yaml::Mapping(map) => {
            let mut out = Map::new();
            for (key, value) in map {
                let key = match key {
                    Yaml::String(s) => s.clone(),
                    other => match json_of(other) {
                        Value::String(s) => s,
                        Value::Null => continue,
                        json => json.to_string(),
                    },
                };
                out.insert(key, json_of(value));
            }
            Value::Object(out)
        }
        Yaml::Tagged(tagged) => json_of(&tagged.value),
    }
}

/// `aliases` and `alias`, each a string or a list. A string is one alias, commas and all
pub fn aliases_of(props: &Map<String, Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for key in ["aliases", "alias"] {
        let values = match props.get(key) {
            Some(Value::Array(items)) => items.iter().filter_map(text_of).collect(),
            Some(value) => text_of(value).into_iter().collect(),
            None => Vec::new(),
        };
        for alias in values {
            if !alias.is_empty() && !out.contains(&alias) {
                out.push(alias);
            }
        }
    }
    out
}

fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// The tag and every tag it nests under: `a/b/c` gives `a`, `a/b` and `a/b/c`
pub fn ancestors(tag: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(slash) = tag[at..].find('/') {
        out.push(tag[..at + slash].to_string());
        at += slash + 1;
    }
    out.push(tag.to_string());
    out
}

fn is_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
}

fn is_datetime(s: &str) -> bool {
    let Some((date, time)) = s.split_at_checked(10) else {
        return false;
    };
    let Some(time) = time.strip_prefix(['T', ' ']) else {
        return false;
    };
    let b = time.as_bytes();
    is_date(date)
        && b.len() >= 5
        && b[2] == b':'
        && b[..2].iter().chain(&b[3..5]).all(u8::is_ascii_digit)
}

/// The type one value has on its own, None for a value that says nothing
pub fn value_type(key: &str, value: &Value) -> Option<PropType> {
    match key {
        "tags" => return Some(PropType::Tags),
        "aliases" | "alias" => return Some(PropType::List),
        _ => {}
    }
    match value {
        Value::Null | Value::Object(_) => None,
        Value::Bool(_) => Some(PropType::Checkbox),
        Value::Number(_) => Some(PropType::Number),
        Value::Array(_) => Some(PropType::List),
        Value::String(s) if is_date(s.trim()) => Some(PropType::Date),
        Value::String(s) if is_datetime(s.trim()) => Some(PropType::Datetime),
        Value::String(_) => Some(PropType::Text),
    }
}

/// One type per key from every value it takes. A date and a datetime make a datetime, a list and
/// text make a list, and any other mix is text
pub fn infer<'a>(maps: impl IntoIterator<Item = &'a Map<String, Value>>) -> Types {
    let mut seen: BTreeMap<String, BTreeSet<PropType>> = BTreeMap::new();
    for map in maps {
        for (key, value) in map {
            if let Some(kind) = value_type(key, value) {
                seen.entry(key.clone()).or_default().insert(kind);
            }
        }
    }
    resolve(seen)
}

/// One type per key from the set of types its values take
pub(crate) fn resolve(seen: BTreeMap<String, BTreeSet<PropType>>) -> Types {
    seen.into_iter()
        .map(|(key, kinds)| {
            let within = |allowed: &[PropType]| kinds.iter().all(|kind| allowed.contains(kind));
            let kind = if kinds.len() == 1 {
                *kinds.first().unwrap_or(&PropType::Text)
            } else if within(&[PropType::Date, PropType::Datetime]) {
                PropType::Datetime
            } else if within(&[PropType::List, PropType::Text]) {
                PropType::List
            } else {
                PropType::Text
            };
            (key, kind)
        })
        .collect()
}

/// The keys a tag's notes are expected to carry, from the note `schemas/<tag>.md`
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Schema {
    pub columns: Vec<(String, PropType)>,
    pub required: Vec<String>,
}

impl Schema {
    /// `properties` maps each key to its type, `required` lists the keys a note must have
    pub fn of(props: &Map<String, Value>) -> Self {
        let mut out = Self::default();
        match props.get("properties") {
            Some(Value::Object(keys)) => {
                for (key, kind) in keys {
                    let kind = kind.as_str().and_then(PropType::parse);
                    out.columns
                        .push((key.clone(), kind.unwrap_or(PropType::Text)));
                }
            }
            Some(Value::Array(keys)) => {
                for key in keys.iter().filter_map(text_of) {
                    out.columns.push((key, PropType::Text));
                }
            }
            _ => {}
        }
        if let Some(Value::Array(keys)) = props.get("required") {
            out.required = keys.iter().filter_map(text_of).collect();
        }
        for key in &out.required {
            if !out.columns.iter().any(|(name, _)| name == key) {
                out.columns.push((key.clone(), PropType::Text));
            }
        }
        out
    }

    /// The columns a tag's page shows, each with the type the schema gives it
    pub fn page_columns(&self) -> Vec<(String, Option<PropType>)> {
        self.columns
            .iter()
            .map(|(key, kind)| (key.clone(), Some(*kind)))
            .collect()
    }

    /// The required keys `props` lacks or leaves empty
    pub fn missing(&self, props: &Map<String, Value>) -> Vec<String> {
        self.required
            .iter()
            .filter(|key| match props.get(key.as_str()) {
                None | Some(Value::Null) => true,
                Some(Value::String(s)) => s.trim().is_empty(),
                Some(Value::Array(items)) => items.is_empty(),
                Some(_) => false,
            })
            .cloned()
            .collect()
    }
}

/// The tag a doc path defines a schema for: `<source>/schemas/<tag>.md`
pub fn schema_tag(path: &str) -> Option<String> {
    let (_, rel) = path.split_once('/')?;
    let tag = rel.strip_prefix("schemas/")?.strip_suffix(".md")?;
    meta::normalize_tag(tag)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(yaml: &str) -> Map<String, Value> {
        match json_of(&serde_yaml::from_str(yaml).unwrap()) {
            Value::Object(map) => map,
            other => panic!("not a mapping: {other}"),
        }
    }

    #[test]
    fn infers_dates_numbers_lists_and_mixes() {
        let notes = [
            map(
                "due: 2026-10-31\nat: 2026-10-31T14:05\nrating: 4\ndone: true\nauthors: [a, b]\ntags: x\nnote: hi\nmixed: 3\nwhen: 2026-01-01\nkind: one",
            ),
            map(
                "due: 2026-11-02\nrating: 4.5\ndone: false\nauthors: c\nmixed: three\nwhen: 2026-01-01 09:00\nkind: [one, two]",
            ),
        ];
        let types = infer(&notes);
        let want = [
            ("due", PropType::Date),
            ("at", PropType::Datetime),
            ("rating", PropType::Number),
            ("done", PropType::Checkbox),
            ("authors", PropType::List),
            ("tags", PropType::Tags),
            ("note", PropType::Text),
            ("mixed", PropType::Text),
            ("when", PropType::Datetime),
            ("kind", PropType::List),
        ];
        for (key, kind) in want {
            assert_eq!(types.get(key), Some(&kind), "{key}");
        }
    }

    #[test]
    fn a_nested_tag_counts_under_each_parent() {
        assert_eq!(ancestors("a/b/c"), ["a", "a/b", "a/b/c"]);
    }

    #[test]
    fn aliases_take_a_string_or_a_list() {
        assert_eq!(
            aliases_of(&map("aliases: [One, Two]\nalias: Three")),
            ["One", "Two", "Three"]
        );
        assert_eq!(aliases_of(&map("aliases: Big, Small")), ["Big, Small"]);
    }

    #[test]
    fn a_schema_lists_columns_and_reports_missing_keys() {
        let schema = Schema::of(&map(
            "properties:\n  author: text\n  rating: number\nrequired: [author, year]",
        ));
        assert_eq!(
            schema.columns,
            [
                ("author".to_string(), PropType::Text),
                ("rating".to_string(), PropType::Number),
                ("year".to_string(), PropType::Text),
            ]
        );
        assert_eq!(schema.missing(&map("author: ''\nyear: 2020")), ["author"]);
        assert_eq!(schema_tag("vault/schemas/Book.md").as_deref(), Some("book"));
        assert_eq!(schema_tag("vault/notes/schemas/book.md"), None);
    }
}
