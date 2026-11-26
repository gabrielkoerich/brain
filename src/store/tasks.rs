use std::sync::LazyLock;

use anyhow::Result;
use regex::Regex;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};

use crate::text::scan::{
    code_fence_ranges, contains_offset, lines_with_offsets, parse_atx_heading,
};
use crate::text::{frontmatter, redact};

static DUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|\s)(?:due:|📅\s*)(\d{4}-\d{2}-\d{2})(?:$|\s)").expect("due regex")
});
static TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|\s)#([\w/-]+)").expect("tag regex"));

/// One `- [ ]` or `- [x]` line of a note
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    /// 1-based, counted from the first line of the file
    pub line: i64,
    pub hash: String,
    pub heading: Option<String>,
    pub text: String,
    pub done: bool,
    pub due: Option<String>,
    pub tags: Vec<String>,
}

/// The tasks of one note, with the note's frontmatter tags that filter them too
#[derive(Debug, Clone, Default)]
pub struct Tasks {
    pub items: Vec<Task>,
    pub note_tags: Vec<String>,
}

impl Tasks {
    /// Line numbers come from `content` as it is on disk, the text from each line after redaction
    pub fn scan(content: &str, note_tags: &[String]) -> Self {
        Self {
            items: scan(content),
            note_tags: note_tags.to_vec(),
        }
    }
}

pub(crate) struct Mark<'a> {
    /// Byte offset of the character between the brackets
    pub at: usize,
    pub done: bool,
    pub text: &'a str,
}

/// A list item that starts with `[ ]`, `[x]` or `[X]`
pub(crate) fn checkbox(line: &str) -> Option<Mark<'_>> {
    let bytes = line.as_bytes();
    let mut i = if line.starts_with('\u{feff}') { 3 } else { 0 };
    while matches!(bytes.get(i), Some(b' ' | b'\t')) {
        i += 1;
    }
    match bytes.get(i)? {
        b'-' | b'*' | b'+' => i += 1,
        b'0'..=b'9' => {
            let start = i;
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
            if i - start > 9 || !matches!(bytes.get(i), Some(b'.' | b')')) {
                return None;
            }

            i += 1;
        }
        _ => return None,
    }
    if !matches!(bytes.get(i), Some(b' ' | b'\t')) {
        return None;
    }

    while matches!(bytes.get(i), Some(b' ' | b'\t')) {
        i += 1;
    }
    if bytes.get(i) != Some(&b'[') || bytes.get(i + 2) != Some(&b']') {
        return None;
    }

    let done = match bytes[i + 1] {
        b' ' => false,
        b'x' | b'X' => true,
        _ => return None,
    };
    let after = i + 3;
    if after < bytes.len() && !matches!(bytes[after], b' ' | b'\t') {
        return None;
    }

    Some(Mark {
        at: i + 1,
        done,
        text: line[after..].trim(),
    })
}

/// Every task line outside frontmatter and code fences, with the headings above it
pub fn scan(content: &str) -> Vec<Task> {
    let body_start =
        frontmatter::split_raw(content).map_or(0, |(_, body)| content.len() - body.len());
    let fences = code_fence_ranges(content);
    let mut headings: Vec<(u8, String)> = Vec::new();
    let mut out = Vec::new();
    for (index, (offset, line, _)) in lines_with_offsets(content).enumerate() {
        if offset < body_start || contains_offset(&fences, offset) {
            continue;
        }

        if let Some((level, text)) = parse_atx_heading(line) {
            while headings.last().is_some_and(|(open, _)| *open >= level) {
                headings.pop();
            }
            headings.push((level, text.to_string()));
            continue;
        }

        let redacted = redact::redact(line).text;
        let Some(mark) = checkbox(&redacted) else {
            continue;
        };
        if mark.text.is_empty() {
            continue;
        }

        let heading = if headings.is_empty() {
            None
        } else {
            let names: Vec<&str> = headings.iter().map(|(_, name)| name.as_str()).collect();
            Some(names.join(" / "))
        };
        out.push(Task {
            line: i64::try_from(index + 1).unwrap_or(i64::MAX),
            hash: hash_of(&redacted),
            heading,
            text: mark.text.to_string(),
            done: mark.done,
            due: due_of(mark.text),
            tags: tags_of(mark.text),
        });
    }
    out
}

fn due_of(text: &str) -> Option<String> {
    DUE.captures(text)
        .map(|cap| cap[1].to_string())
        .filter(|date| valid_date(date))
}

fn tags_of(text: &str) -> Vec<String> {
    TAG.captures_iter(text)
        .map(|cap| cap[1].to_string())
        .filter(|tag| !tag.chars().all(|c| c.is_ascii_digit()))
        .collect()
}

pub(crate) fn valid_date(date: &str) -> bool {
    let parts: Vec<u32> = date
        .split('-')
        .filter_map(|part| part.parse().ok())
        .collect();
    date.len() == 10 && matches!(parts[..], [_, 1..=12, 1..=31])
}

/// The hash a toggle sends back. It covers the line after redaction, so the index stores no secret
pub fn line_hash(line: &str) -> String {
    hash_of(&redact::redact(line).text)
}

pub(crate) fn hash_of(line: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(line.as_bytes()));
    digest[..16].to_string()
}

/// Replaces the task rows of one doc, inside the caller's transaction
pub(crate) fn store(conn: &Connection, doc_id: i64, tasks: &Tasks) -> Result<()> {
    conn.execute("DELETE FROM tasks WHERE doc_id = ?1", [doc_id])?;
    let note_tags = joined(&tasks.note_tags);
    for task in &tasks.items {
        conn.execute(
            "INSERT OR REPLACE INTO tasks (doc_id, line, hash, heading, text, done, due, tags, note_tags)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                doc_id,
                task.line,
                task.hash,
                task.heading,
                task.text,
                task.done,
                task.due,
                joined(&task.tags),
                note_tags,
            ],
        )?;
    }
    Ok(())
}

/// Spaces around every tag, so a filter matches a whole tag with `instr`
fn joined(tags: &[String]) -> String {
    if tags.is_empty() {
        return String::new();
    }

    let tags: Vec<String> = tags
        .iter()
        .map(|tag| {
            tag.trim_start_matches('#')
                .replace(char::is_whitespace, "-")
        })
        .collect();
    format!(" {} ", tags.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_reads_tasks_with_headings_due_dates_and_tags_outside_code() {
        let text = "---\ntitle: Plan\ntags: [work]\n---\n\n# Plan\n\n## Next\n\n- [ ] ship the #release due:2026-11-05\n  - [x] write notes 📅 2026-11-01\n* [X] old\n1. [ ] numbered #ops/db\n- [-] cancelled\n- [ ]\n-[ ] no space\n\n```\n- [ ] in code\n```\n";
        let tasks = scan(text);
        let got: Vec<(i64, &str, bool, Option<&str>)> = tasks
            .iter()
            .map(|task| {
                (
                    task.line,
                    task.text.as_str(),
                    task.done,
                    task.due.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    10,
                    "ship the #release due:2026-11-05",
                    false,
                    Some("2026-11-05")
                ),
                (11, "write notes 📅 2026-11-01", true, Some("2026-11-01")),
                (12, "old", true, None),
                (13, "numbered #ops/db", false, None),
            ]
        );
        assert_eq!(tasks[0].heading.as_deref(), Some("Plan / Next"));
        assert_eq!(tasks[0].tags, vec!["release"]);
        assert_eq!(tasks[3].tags, vec!["ops/db"]);
        assert_eq!(
            tasks[0].hash,
            line_hash("- [ ] ship the #release due:2026-11-05")
        );
    }
}
