//! The frontmatter hash of the body brain wrote, which tells a body changed by hand

use anyhow::Result;
use rusqlite::{Transaction, params};

use super::Row;
use super::files::{body_of, sha256_hex};
use crate::text::frontmatter::{split_and_parse, upsert_fields};

pub(super) const HANDOFF: &str = "handoff_hash";
pub(super) const MEMORY: &str = "memory_hash";

/// The hash of a text as a mark holds it. Line endings and blank ends do not count, since git changes them
pub(super) fn text_hash(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    // The prefix keeps a hash of digits alone a string in YAML
    format!("sha256-{}", &sha256_hex(text.trim().as_bytes())[..16])
}

/// `note` with the mark of its own body
pub(super) fn stamp(note: &str, key: &str) -> String {
    upsert_fields(note, &[(key, &text_hash(&body_of(note)))])
}

/// Whether the body is the marked one, None when the note has no mark
fn holds(note: &str, key: &str) -> Option<bool> {
    if !note.contains(key) {
        return None;
    }

    let fields = split_and_parse(note).0.mapping;
    let mark = fields.get(key)?.as_str()?;
    Some(mark == text_hash(&body_of(note)))
}

pub(super) fn has(note: &str, key: &str) -> bool {
    holds(note, key).is_some()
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
 * Whether brain wrote the body `note` holds. A note from before the mark is brain's when the newest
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
