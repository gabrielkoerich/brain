//! The frontmatter hash of the note brain wrote, which tells a note changed by hand

use anyhow::Result;
use rusqlite::{Transaction, params};

use super::Row;
use super::files::sha256_hex;
use crate::text::frontmatter::{split_and_parse, split_raw, upsert_fields};

pub(super) const HANDOFF: &str = "handoff_hash";
pub(super) const MEMORY: &str = "memory_hash";

/// The hash of a text as a mark holds it. Line endings and blank ends do not count, since git changes them
pub(super) fn text_hash(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    // The prefix keeps a hash of digits alone a string in YAML
    format!("sha256-{}", &sha256_hex(text.trim().as_bytes())[..16])
}

/// The keys decay sets with no restamp, and the marks
const NOT_HASHED: [&str; 5] = ["status", "stale_since", "status_at", HANDOFF, MEMORY];

fn note_hash(note: &str) -> String {
    let (yaml, body) = split_raw(note).unwrap_or(("", note));
    let kept: String = yaml
        .split_inclusive('\n')
        .filter(|line| {
            line.split_once(':')
                .is_none_or(|(key, _)| !NOT_HASHED.contains(&key))
        })
        .collect();
    text_hash(&format!("{kept}\n{}", body.trim()))
}

/// `note` with the mark of its own text
pub(super) fn stamp(note: &str, key: &str) -> String {
    upsert_fields(note, &[(key, &note_hash(note))])
}

/// Whether the text is the marked one, None when the note has no mark
fn holds(note: &str, key: &str) -> Option<bool> {
    if !note.contains(key) {
        return None;
    }

    let fields = split_and_parse(note).0.mapping;
    let mark = fields.get(key)?.as_str()?;
    Some(mark == note_hash(note))
}

pub(super) fn has(note: &str, key: &str) -> bool {
    holds(note, key).is_some()
}

/// Whether the mark says somebody else changed the note
pub(super) fn broken(note: &str, key: &str) -> bool {
    holds(note, key) == Some(false)
}

/// The mark of a changed note, for a write that is no hand edit. One that did not hold stays as it
/// is, so a hand edit under the change still shows
pub(crate) fn restamp(old: &str, new: String) -> String {
    [HANDOFF, MEMORY]
        .into_iter()
        .filter(|key| holds(old, key) == Some(true))
        .fold(new, |note, key| stamp(&note, key))
}

/**
 * Whether brain wrote the text `note` holds. A note from before the mark is brain's when the newest
 * `kind` event of its path is at the row's rev, since any change after that write raises the rev.
 * Without such an event nobody knows, so the answer is no and the caller keeps the text
 **/
pub(super) fn is_own(
    tx: &Transaction<'_>,
    row: &Row,
    note: &str,
    (key, kind): (&str, &str),
) -> Result<bool> {
    if let Some(held) = holds(note, key) {
        return Ok(held);
    }

    // A note the owner made has no source, and its rev 1 could be the one of a note removed before
    Ok(tx.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM docs WHERE id = ?1 AND source IS NOT NULL AND rev = (
                 SELECT json_extract(payload, '$.rev') FROM events
                 WHERE kind = ?2 AND json_extract(payload, '$.path') = ?3
                 ORDER BY id DESC LIMIT 1))",
        params![row.id, kind, row.path],
        |found| found.get(0),
    )?)
}
