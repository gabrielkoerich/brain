//! The learnings a session yields and the entry format of a topic's `entries.md`

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Learnings {
    #[serde(default)]
    pub decisions: Vec<String>,
    #[serde(default)]
    pub corrections: Vec<String>,
    #[serde(default)]
    pub gotchas: Vec<String>,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub facts: Vec<String>,
    #[serde(default)]
    pub open_threads: Vec<String>,
    /// The handoff part: what the session set out to do, where it stopped and what comes next
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub goal: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub state: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub next: String,
}

/// Two learnings at or above this token similarity are one learning
pub const MERGE_SIMILARITY: f64 = 0.9;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub scope: String,
    pub project: Option<String>,
    pub topic: String,
    pub text: String,
    pub sessions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub date: String,
    pub id: String,
    pub text: String,
    pub sessions: Vec<String>,
}

/// Jaccard over every word, so "version one" and "version two" stay apart
pub fn similarity(left: &str, right: &str) -> f64 {
    jaccard(&words(left), &words(right))
}

fn words(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

pub(crate) fn entry_id(text: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
    digest[..8].to_string()
}

/// Entries of an `entries.md` body. A `Same as <id>` entry adds its sessions to that entry
pub(crate) fn parse_entries(body: &str) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for section in body.split("\n## ").skip(1) {
        let mut lines = section.lines();
        let heading = lines.next().unwrap_or("");
        let mut parts = heading.split_whitespace();
        let date = parts.next().unwrap_or("").to_string();
        let Some(id) = parts.next() else {
            continue;
        };
        let mut text = Vec::new();
        let mut sessions = Vec::new();
        let mut same_as = None;
        for line in lines {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("Sources:") {
                sessions = wikilinks(rest);
            } else if let Some(rest) = line.strip_prefix("Same as ") {
                same_as = Some(rest.trim_end_matches('.').trim().to_string());
            } else if !line.starts_with("Related:") && !line.is_empty() {
                text.push(line);
            }
        }
        if let Some(target) = same_as
            && let Some(&at) = index.get(&target)
        {
            for session in sessions {
                if !out[at].sessions.contains(&session) {
                    out[at].sessions.push(session);
                }
            }
            continue;
        }
        index.insert(id.to_string(), out.len());
        out.push(Entry {
            date,
            id: id.to_string(),
            text: text.join(" "),
            sessions,
        });
    }
    out
}

pub(crate) fn render_entry(
    date: &str,
    id: &str,
    text: &str,
    sessions: &[String],
    related: &[String],
) -> String {
    let mut out = format!("\n## {date} {id}\n\n{text}\n\n");
    let _ = writeln!(out, "Sources: {}", links(sessions));
    if !related.is_empty() {
        let _ = writeln!(out, "Related: {}", links(related));
    }
    out
}

pub(crate) fn render_repeat(date: &str, id: &str, same_as: &str, sessions: &[String]) -> String {
    format!(
        "\n## {date} {id}\n\nSame as {same_as}.\n\nSources: {}\n",
        links(sessions)
    )
}

fn links(names: &[String]) -> String {
    names
        .iter()
        .map(|name| format!("[[{name}]]"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn wikilinks(text: &str) -> Vec<String> {
    text.split("[[")
        .skip(1)
        .filter_map(|part| part.split_once("]]").map(|(name, _)| name))
        .map(|name| name.split('|').next().unwrap_or(name).trim().to_string())
        .filter(|name| !name.is_empty())
        .collect()
}

pub(crate) fn tokens(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|token| token.chars().count() >= 4)
        .map(str::to_lowercase)
        .collect()
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "ranks and counts are far below 2^52, so they convert to f64 exactly"
)]
pub(crate) fn jaccard(left: &HashSet<String>, right: &HashSet<String>) -> f64 {
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    let shared = left.intersection(right).count();
    let union = left.union(right).count();
    if union == 0 {
        0.0
    } else {
        shared as f64 / union as f64
    }
}
