//! `~/.local/share/opencode/opencode.db`, a `session` → `message` → `part` tree with JSON payloads

use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use super::{Builder, Cx, Meta, OPENCODE, Outcome, Session, flatten, hash};
use crate::clock;

/// Part types that are harness bookkeeping, not conversation
const IGNORED: &[&str] = &[
    "agent",
    "compaction",
    "file",
    "patch",
    "snapshot",
    "step-finish",
    "step-start",
];

struct Row {
    id: String,
    title: String,
    directory: String,
    model: Option<String>,
    /// The session whose task tool started this one
    parent: Option<String>,
    created: i64,
    updated: i64,
}

pub(crate) fn collect(cx: &mut Cx<'_>, db: &Path) -> Result<()> {
    // Read-only, since opencode owns this file and brain never writes to an external source
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open {}", db.display()))?;

    for (seen, row) in sessions(&conn)?.into_iter().enumerate() {
        if cx.at_limit(seen) {
            return Ok(());
        }

        let mtime = row.updated / 1_000;
        if cx.unchanged(OPENCODE, &row.id, mtime)? {
            continue;
        }

        let parts = parts(&conn, &row.id)?;
        match parse(&row, &parts) {
            Some(session) => cx.store(&session, hash(digest(&parts).as_bytes()), mtime)?,
            None => cx.ignore(OPENCODE, &row.id, mtime)?,
        }
    }
    Ok(())
}

fn sessions(conn: &Connection) -> Result<Vec<Row>> {
    // An older database may lack the column, and its sessions then name no parent
    let parent: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('session') WHERE name = 'parent_id')",
        [],
        |row| row.get(0),
    )?;
    let parent = if parent { "parent_id" } else { "NULL" };
    let mut stmt = conn.prepare(&format!(
        "SELECT id, title, directory, model, time_created, time_updated, {parent}
         FROM session ORDER BY time_created"
    ))?;
    let rows = stmt.query_map([], |row| {
        Ok(Row {
            id: row.get(0)?,
            title: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            directory: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            model: row.get(3)?,
            created: row.get(4)?,
            updated: row.get(5)?,
            parent: row.get(6)?,
        })
    })?;
    Ok(rows.filter_map(Result::ok).collect())
}

/// `(role, part json)` in the order opencode wrote them
fn parts(conn: &Connection, session: &str) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT json_extract(m.data, '$.role'), p.data
         FROM part p JOIN message m ON m.id = p.message_id
         WHERE p.session_id = ?1 ORDER BY p.time_created, p.id",
    )?;
    let rows = stmt.query_map([session], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?.unwrap_or_default(),
            row.get::<_, String>(1)?,
        ))
    })?;
    Ok(rows.filter_map(Result::ok).collect())
}

/// Hashed in place of a file, since the session has no file of its own
fn digest(parts: &[(String, String)]) -> String {
    parts
        .iter()
        .map(|(role, data)| format!("{role}\u{1}{data}"))
        .collect::<Vec<_>>()
        .join("\u{2}")
}

fn parse(row: &Row, parts: &[(String, String)]) -> Option<Session> {
    let mut builder = Builder::new(OPENCODE, &row.id);
    builder.title(&row.title);
    builder.describe(Meta {
        cwd: Some(row.directory.clone()),
        model: row.model.as_deref().and_then(model_name),
        parent: row.parent.clone().filter(|parent| !parent.is_empty()),
        ..Meta::default()
    });
    builder.stamp(Some(&clock::format_utc(unix_secs(row.created))));
    builder.stamp(Some(&clock::format_utc(unix_secs(row.updated))));

    for (role, data) in parts {
        builder.record();
        let Ok(part) = serde_json::from_str::<Value>(data) else {
            builder.unknown();
            continue;
        };
        let Some(kind) = part.get("type").and_then(Value::as_str) else {
            builder.unknown();
            continue;
        };

        match kind {
            "text" if role == "user" => builder.user(&flatten(&part)),
            "text" => builder.assistant(&flatten(&part)),
            "reasoning" => builder.thinking(&flatten(&part)),
            "tool" => tool(&mut builder, &part),
            kind if IGNORED.contains(&kind) => builder.dropped(),
            _ => builder.unknown(),
        }
    }
    builder.finish()
}

fn tool(builder: &mut Builder, part: &Value) {
    let name = part.get("tool").and_then(Value::as_str).unwrap_or_default();
    let state = part.get("state");
    let status = state
        .and_then(|state| state.get("status"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let input = state
        .and_then(|state| state.get("input"))
        .map(ToString::to_string)
        .unwrap_or_default();
    let output = state
        .and_then(|state| state.get("output").or_else(|| state.get("error")))
        .map(flatten)
        .unwrap_or_default();
    let outcome = if status == "error" {
        Outcome::Failed
    } else {
        Outcome::Ok
    };
    builder.tool(name, &input, &output, outcome);
}

/// `{"id":"claude-opus-5","providerID":"anthropic"}` or a bare model name in older rows
fn model_name(model: &str) -> Option<String> {
    let Ok(value) = serde_json::from_str::<Value>(model) else {
        return Some(model.to_string()).filter(|name| !name.is_empty());
    };
    value
        .get("id")
        .or_else(|| value.get("modelID"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| value.as_str().map(str::to_string))
}

/// opencode stores milliseconds
fn unix_secs(millis: i64) -> u64 {
    u64::try_from(millis / 1_000).unwrap_or(0)
}

#[cfg(test)]
pub(crate) const FIXTURE_SQL: &str = include_str!("../../../tests/fixtures/sessions/opencode.sql");

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::vault::session::{self, Turn};

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&session::with_home(FIXTURE_SQL, Path::new("/home/alice")))
            .unwrap();
        (dir, path)
    }

    #[test]
    fn parses_the_fixture_and_counts_what_it_skipped() {
        let (_dir, path) = fixture();
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let rows = sessions(&conn).unwrap();
        assert_eq!(rows.len(), 2);

        let row = &rows[0];
        let parts = parts(&conn, &row.id).unwrap();
        assert_eq!(parts.len(), 10);
        let session = parse(row, &parts).unwrap();

        assert_eq!(session.counts.records, 10);
        assert_eq!(session.counts.unknown, 2);
        assert_eq!(session.counts.dropped, 3);
        assert_eq!(
            session.title.as_deref(),
            Some("Reviewing search filter PR 42")
        );
        assert_eq!(session.model.as_deref(), Some("longcat-2.5-preview-free"));
        assert_eq!(session.started.as_deref(), Some("2026-10-29T00:00:00Z"));
        assert_eq!(session.updated.as_deref(), Some("2026-10-29T01:00:00Z"));

        let kinds: Vec<&str> = session
            .turns
            .iter()
            .map(|turn| match turn {
                Turn::User(_) => "user",
                Turn::Assistant(_) => "assistant",
                Turn::Summary { .. } => "summary",
                Turn::Thinking(_) => "thinking",
                Turn::Tool { .. } => "tool",
            })
            .collect();
        assert_eq!(kinds, ["user", "thinking", "tool", "tool", "assistant"]);

        let failed: Vec<(&str, bool)> = session
            .turns
            .iter()
            .filter_map(|turn| match turn {
                Turn::Tool { name, error, .. } => Some((name.as_str(), *error)),
                _ => None,
            })
            .collect();
        assert_eq!(failed, [("bash", false), ("read", true)]);
    }

    #[test]
    fn a_task_session_names_its_parent_when_the_table_has_the_column() {
        let (_dir, path) = fixture();
        let conn = Connection::open(&path).unwrap();
        assert!(
            sessions(&conn)
                .unwrap()
                .iter()
                .all(|row| row.parent.is_none())
        );

        conn.execute_batch(
            "ALTER TABLE session ADD COLUMN parent_id TEXT;
             UPDATE session SET parent_id = 'ses_scratch0000000000000000'
             WHERE id = 'ses_0a1b2c3d4e5fAbCdEfGhIjKl01';",
        )
        .unwrap();
        let rows = sessions(&conn).unwrap();
        let session = parse(&rows[0], &parts(&conn, &rows[0].id).unwrap()).unwrap();
        assert_eq!(
            session.parent.as_deref(),
            Some("ses_scratch0000000000000000")
        );
        assert!(
            session::render(&session, "webapp")
                .contains("parent: \"opencode:session/ses_scratch0000000000000000\"\n")
        );
    }

    #[test]
    fn a_changed_part_changes_the_digest() {
        let one = vec![("user".to_string(), "{\"type\":\"text\"}".to_string())];
        let two = vec![("user".to_string(), "{\"type\":\"texx\"}".to_string())];
        assert_ne!(digest(&one), digest(&two));
        assert_eq!(digest(&one), digest(&one.clone()));
    }

    #[test]
    fn reads_the_model_id_out_of_json_or_plain_text() {
        assert_eq!(
            model_name(r#"{"id":"longcat-2.5","providerID":"opencode"}"#).as_deref(),
            Some("longcat-2.5")
        );
        assert_eq!(
            model_name(r#"{"providerID":"anthropic","modelID":"claude-opus-5"}"#).as_deref(),
            Some("claude-opus-5")
        );
        assert_eq!(
            model_name("gpt-5.2-codex").as_deref(),
            Some("gpt-5.2-codex")
        );
        assert_eq!(model_name(""), None);
    }
}
