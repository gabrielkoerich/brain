//! `~/.local/share/opencode/opencode.db`. opencode 1 keeps a `session` → `message` → `part` tree with
//! JSON payloads. opencode 2 keeps `session_v2` → `session_message`, with an assistant's parts inside
//! the message or in `session_part`, and copies the older sessions over

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

use super::{Builder, Cx, Meta, OPENCODE, Outcome, Session, flatten, hash};
use crate::clock;

/// Part types that are harness bookkeeping, not conversation
const IGNORED: &[&str] = &[
    "agent",
    "file",
    "idle",
    "location-switched",
    "patch",
    "snapshot",
    "step-finish",
    "step-start",
    "synthetic",
    "system",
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
    /// Set by `opencode run --archived`, which a script uses to keep a one-off job out of the lists
    archived: bool,
}

pub(crate) fn collect(cx: &mut Cx<'_>, db: &Path) -> Result<()> {
    // Read-only, since opencode owns this file and brain never writes to an external source
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open {}", db.display()))?;

    let (archived, rows): (Vec<Row>, Vec<Row>) =
        sessions(&conn)?.into_iter().partition(|row| row.archived);
    cx.archived(archived.len());
    for (seen, row) in rows.into_iter().enumerate() {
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

fn has_table(conn: &Connection, name: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [name],
        |row| row.get(0),
    )?)
}

/// Every session once, oldest first. `session_v2` wins, and `session` adds what was never copied over
fn sessions(conn: &Connection) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    if has_table(conn, "session_v2")? {
        rows = session_rows(conn, "session_v2")?;
    }
    if has_table(conn, "session")? {
        let known: HashSet<String> = rows.iter().map(|row| row.id.clone()).collect();
        rows.extend(
            session_rows(conn, "session")?
                .into_iter()
                .filter(|row| !known.contains(&row.id)),
        );
    }
    rows.sort_by_key(|row| row.created);
    Ok(rows)
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
        [table, column],
        |row| row.get(0),
    )?)
}

fn session_rows(conn: &Connection, table: &str) -> Result<Vec<Row>> {
    // An older database may lack these columns, and its sessions then name no parent and are not archived
    let parent = if has_column(conn, table, "parent_id")? {
        "parent_id"
    } else {
        "NULL"
    };
    let archived = if has_column(conn, table, "time_archived")? {
        "time_archived IS NOT NULL"
    } else {
        "0"
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT id, title, directory, model, time_created, time_updated, {parent}, {archived}
         FROM {table} ORDER BY time_created"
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
            archived: row.get(7)?,
        })
    })?;
    Ok(rows.filter_map(Result::ok).collect())
}

/// `(role, part json)` in the order opencode wrote them. A session with no opencode 2 messages is
/// read from the older tables
fn parts(conn: &Connection, session: &str) -> Result<Vec<(String, String)>> {
    if has_table(conn, "session_message")? {
        let parts = parts_v2(conn, session)?;
        if !parts.is_empty() {
            return Ok(parts);
        }
    }
    if !has_table(conn, "part")? {
        return Ok(Vec::new());
    }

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

/**
 * opencode 2 as the parts of opencode 1, so one parser reads both. A user message is its text. An
 * assistant message is the parts in its `content`, or its `session_part` rows when a newer opencode
 * left `content` empty. Any other message type becomes a part of that type, which `parse` drops when
 * it is bookkeeping and counts when it is unknown
 **/
fn parts_v2(conn: &Connection, session: &str) -> Result<Vec<(String, String)>> {
    let mut stored: HashMap<String, Vec<String>> = HashMap::new();
    if has_table(conn, "session_part")? {
        let mut stmt = conn.prepare(
            "SELECT message_id, data FROM session_part
             WHERE session_id = ?1 ORDER BY message_id, ordinal",
        )?;
        let rows = stmt.query_map([session], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for (message, data) in rows.filter_map(Result::ok) {
            stored.entry(message).or_default().push(data);
        }
    }

    let mut stmt = conn
        .prepare("SELECT id, type, data FROM session_message WHERE session_id = ?1 ORDER BY seq")?;
    let rows = stmt.query_map([session], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut parts = Vec::new();
    for (id, kind, data) in rows.filter_map(Result::ok) {
        let data = serde_json::from_str::<Value>(&data).unwrap_or(Value::Null);
        match kind.as_str() {
            "user" => {
                let text = data.get("text").and_then(Value::as_str).unwrap_or_default();
                parts.push((kind, json!({"type": "text", "text": text}).to_string()));
            }
            "assistant" => {
                let inline = data
                    .get("content")
                    .and_then(Value::as_array)
                    .filter(|content| !content.is_empty());
                match inline {
                    Some(content) => {
                        parts.extend(content.iter().map(|part| (kind.clone(), part.to_string())));
                    }
                    None => parts.extend(
                        stored
                            .remove(&id)
                            .unwrap_or_default()
                            .into_iter()
                            .map(|part| (kind.clone(), part)),
                    ),
                }
            }
            // Its summary is what the session keeps of the turns opencode cut, so it stays
            "compaction" => parts.push((
                String::new(),
                json!({
                    "type": kind,
                    "summary": data.get("summary"),
                    "at": data.pointer("/time/created"),
                })
                .to_string(),
            )),
            _ => parts.push((String::new(), json!({"type": kind}).to_string())),
        }
    }
    Ok(parts)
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
            // opencode 1 has a compaction part with no text, which is bookkeeping
            "compaction" => match part.get("summary").and_then(Value::as_str) {
                Some(summary) => {
                    let at = part
                        .get("at")
                        .and_then(Value::as_i64)
                        .map(|at| clock::format_utc(unix_secs(at)));
                    builder.summary(summary, at.as_deref());
                }
                None => builder.dropped(),
            },
            kind if IGNORED.contains(&kind) => builder.dropped(),
            _ => builder.unknown(),
        }
    }
    builder.finish()
}

fn tool(builder: &mut Builder, part: &Value) {
    // opencode 2 names the tool in `name` and keeps its output in `content`
    let name = part
        .get("tool")
        .or_else(|| part.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let state = part.get("state");
    let status = state
        .and_then(|state| state.get("status"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let input = state
        .and_then(|state| state.get("input"))
        .map(ToString::to_string)
        .unwrap_or_default();
    let output = state.map(output).unwrap_or_default();
    let outcome = if status == "error" {
        Outcome::Failed
    } else {
        Outcome::Ok
    };
    builder.tool(name, &input, &output, outcome);
}

/// What the tool returned. opencode 2 has `content`, a list where a file part holds base64 that
/// stays out, and an `error` object in place of opencode 1's string
fn output(state: &Value) -> String {
    if let Some(output) = state.get("output").filter(|output| !output.is_null()) {
        return flatten(output);
    }
    let content = match state.get("content") {
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => flatten(other),
        None => String::new(),
    };
    // A failed tool often has an empty content beside its error, and the error says why
    let error = state
        .get("error")
        .map(|error| flatten(error.get("message").unwrap_or(error)))
        .unwrap_or_default();
    match (content.trim().is_empty(), error.is_empty()) {
        (true, _) => error,
        (false, true) => content,
        (false, false) => format!("{content}\n{error}"),
    }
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
    use crate::vault::session::tests::{Scripted, Tree};
    use crate::vault::session::{self, Turn, collect_into};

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
    fn an_archived_session_is_counted_and_left_out_until_it_is_unarchived() {
        let tree = Tree::new();
        let db = tree.opts.opencode.clone().unwrap();
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "ALTER TABLE session ADD COLUMN time_archived INTEGER;
             UPDATE session SET time_archived = 1793236000000
             WHERE id = 'ses_0a1b2c3d4e5fAbCdEfGhIjKl01';",
        )
        .unwrap();
        let id = "opencode/ses_0a1b2c3d4e5fAbCdEfGhIjKl01".to_string();

        let sink = Scripted::default();
        let stats = collect_into(&tree.opts, &sink, None).unwrap();
        assert_eq!(stats.archived, 1, "{stats:?}");
        assert!(!sink.ids().contains(&id), "{:?}", sink.ids());
        assert!(
            sink.ids()
                .iter()
                .any(|pushed| pushed.starts_with("opencode/"))
        );

        conn.execute_batch("UPDATE session SET time_archived = NULL;")
            .unwrap();
        let sink = Scripted::default();
        let stats = collect_into(&tree.opts, &sink, None).unwrap();
        assert_eq!(stats.archived, 0, "{stats:?}");
        assert!(sink.ids().contains(&id), "{:?}", sink.ids());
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

    /// The fixture as opencode 2 leaves it: the old tables stay, and `session_v2` holds a copy of
    /// the first old session plus two sessions the old tables never see
    fn fixture_v2() -> (tempfile::TempDir, PathBuf) {
        let (dir, path) = fixture();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, title TEXT, directory TEXT NOT NULL,
                model TEXT, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL);
            CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL,
                seq INTEGER NOT NULL, data TEXT NOT NULL);
            CREATE TABLE session_part (message_id TEXT NOT NULL, session_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
                type TEXT NOT NULL, data TEXT NOT NULL, PRIMARY KEY (message_id, ordinal));

            INSERT INTO session_v2 SELECT id, NULL, title, directory, model, time_created, time_updated
                FROM session WHERE id = 'ses_0a1b2c3d4e5fAbCdEfGhIjKl01';
            INSERT INTO session_v2 VALUES
                ('ses_new_inline', 'ses_0a1b2c3d4e5fAbCdEfGhIjKl01', NULL, '/home/alice/Projects/webapp',
                 '{"id": "inkling-2", "providerID": "local"}', 1793300000000, 1793300600000),
                ('ses_new_parts', NULL, 'Parts in their own table', '/home/alice/Projects/webapp', NULL,
                 1793400000000, 1793400600000);

            INSERT INTO session_message VALUES
                ('c3', 'ses_0a1b2c3d4e5fAbCdEfGhIjKl01', 'assistant', 3, '{"content": [{"type": "text", "text": "Copied answer."}]}'),
                ('c2', 'ses_0a1b2c3d4e5fAbCdEfGhIjKl01', 'compaction', 2, '{"status": "completed", "reason": "auto", "summary": "Earlier the user asked about PR 42.", "recent": "x", "time": {"created": 1793232000500}}'),
                ('c1', 'ses_0a1b2c3d4e5fAbCdEfGhIjKl01', 'user', 1, '{"text": "Copied question"}'),
                ('m1', 'ses_new_inline', 'system', 1, '{"text": "instructions"}'),
                ('m2', 'ses_new_inline', 'user', 2, '{"text": "Why is the build red?", "files": [{"data": "AAAA"}]}'),
                ('m3', 'ses_new_inline', 'assistant', 3, '{"content": [
                    {"type": "reasoning", "text": "Look at the log."},
                    {"type": "tool", "name": "shell", "state": {"status": "completed", "input": {"command": "just test"}, "content": [{"type": "text", "text": "1 failed"}, {"type": "file", "mime": "application/pdf", "uri": "data:BBBB"}]}},
                    {"type": "tool", "name": "read", "state": {"status": "error", "input": {"path": "x"}, "error": {"type": "aborted", "message": "Step interrupted"}}},
                    {"type": "text", "text": "One test fails on a date."}]}'),
                ('m4', 'ses_new_inline', 'idle', 4, '{"outcome": "done"}'),
                ('m5', 'ses_new_inline', 'hologram', 5, '{}'),
                ('p1', 'ses_new_parts', 'user', 1, '{"text": "And now?"}'),
                ('p2', 'ses_new_parts', 'assistant', 2, '{"content": []}');
            INSERT INTO session_part VALUES
                ('p2', 'ses_new_parts', 1, 'text', '{"type": "text", "text": "Second answer."}'),
                ('p2', 'ses_new_parts', 0, 'reasoning', '{"type": "reasoning", "text": "Think."}');
            "#,
        )
        .unwrap();
        (dir, path)
    }

    fn kinds(session: &Session) -> Vec<&'static str> {
        session
            .turns
            .iter()
            .map(|turn| match turn {
                Turn::User(_) => "user",
                Turn::Assistant(_) => "assistant",
                Turn::Summary { .. } => "summary",
                Turn::Thinking(_) => "thinking",
                Turn::Tool { .. } => "tool",
            })
            .collect()
    }

    #[test]
    fn opencode_2_sessions_are_read_and_the_older_ones_are_still_there() {
        let (_dir, path) = fixture_v2();
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let rows = sessions(&conn).unwrap();
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        // The copied session is listed once, and the one that was never copied stays
        assert_eq!(
            ids,
            [
                "ses_0a1b2c3d4e5fAbCdEfGhIjKl01",
                "ses_scratch0000000000000000",
                "ses_new_inline",
                "ses_new_parts"
            ]
        );

        // A copied session is read from its opencode 2 messages, in seq order, with its summary
        let copied = parse(&rows[0], &parts(&conn, &rows[0].id).unwrap()).unwrap();
        assert_eq!(kinds(&copied), ["user", "summary", "assistant"]);
        let text = session::render(&copied, "webapp");
        assert!(
            text.contains(
                "\n## summary at 2026-10-29T00:00:00Z\n\nEarlier the user asked about PR 42."
            ),
            "{text}"
        );
        assert!(text.contains("Copied answer."), "{text}");

        let inline = parse(&rows[2], &parts(&conn, &rows[2].id).unwrap()).unwrap();
        assert_eq!(
            kinds(&inline),
            ["user", "thinking", "tool", "tool", "assistant"]
        );
        assert_eq!(inline.model.as_deref(), Some("inkling-2"));
        assert_eq!(
            inline.parent.as_deref(),
            Some("ses_0a1b2c3d4e5fAbCdEfGhIjKl01")
        );
        assert_eq!(inline.counts.dropped, 2, "system and idle");
        assert_eq!(inline.counts.unknown, 1, "a message type no parser knows");
        let text = session::render(&inline, "webapp");
        assert!(text.contains("Why is the build red?"), "{text}");
        assert!(text.contains("1 failed"), "{text}");
        assert!(text.contains("One test fails on a date."), "{text}");
        assert!(!text.contains("AAAA"), "an attached file stays out: {text}");
        assert!(
            !text.contains("BBBB"),
            "a file a tool returned stays out: {text}"
        );
        assert!(text.contains("Step interrupted"), "{text}");
        assert!(
            !text.contains("\"aborted\""),
            "the error is its message: {text}"
        );
        let tools: Vec<(&str, bool)> = inline
            .turns
            .iter()
            .filter_map(|turn| match turn {
                Turn::Tool { name, error, .. } => Some((name.as_str(), *error)),
                _ => None,
            })
            .collect();
        assert_eq!(tools, [("shell", false), ("read", true)]);

        let stored = parse(&rows[3], &parts(&conn, &rows[3].id).unwrap()).unwrap();
        assert_eq!(kinds(&stored), ["user", "thinking", "assistant"]);
        assert_eq!(stored.title.as_deref(), Some("Parts in their own table"));
    }

    #[test]
    fn an_opencode_1_compaction_part_is_dropped_and_counted() {
        let (_dir, path) = fixture();
        let conn = Connection::open(&path).unwrap();
        let row = &sessions(&conn).unwrap()[0];
        let parts = vec![
            (
                "user".to_string(),
                r#"{"type": "text", "text": "hello"}"#.to_string(),
            ),
            (
                "assistant".to_string(),
                r#"{"type": "compaction", "auto": true}"#.to_string(),
            ),
        ];
        let session = parse(row, &parts).unwrap();
        assert_eq!(kinds(&session), ["user"]);
        assert_eq!(session.counts.dropped, 1);
        assert_eq!(session.counts.unknown, 0);
    }

    #[test]
    fn a_tool_output_is_its_text_and_its_error_message() {
        for (state, want) in [
            (r#"{"output": "done"}"#, "done"),
            (r#"{"output": null, "error": "old string"}"#, "old string"),
            (
                r#"{"content": [{"type": "text", "text": "a"}, {"type": "file", "uri": "data:X"}, {"type": "text", "text": "b"}]}"#,
                "a\nb",
            ),
            (r#"{"content": "plain"}"#, "plain"),
            (
                r#"{"status": "error", "content": [{"type": "text", "text": ""}], "error": {"type": "tool.execution", "message": "boom"}}"#,
                "boom",
            ),
            (
                r#"{"status": "error", "content": [{"type": "text", "text": "partial"}], "error": {"message": "boom"}}"#,
                "partial\nboom",
            ),
            (r#"{"status": "completed"}"#, ""),
        ] {
            let state: Value = serde_json::from_str(state).unwrap();
            assert_eq!(output(&state), want, "{state}");
        }
    }

    #[test]
    fn a_copied_session_with_no_opencode_2_messages_reads_its_old_parts() {
        let (_dir, path) = fixture_v2();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "DELETE FROM session_message WHERE session_id = 'ses_0a1b2c3d4e5fAbCdEfGhIjKl01';",
        )
        .unwrap();
        let rows = sessions(&conn).unwrap();
        let old = parse(&rows[0], &parts(&conn, &rows[0].id).unwrap()).unwrap();
        assert_eq!(
            kinds(&old),
            ["user", "thinking", "tool", "tool", "assistant"]
        );
    }

    #[test]
    fn a_database_with_only_the_opencode_2_tables_is_read() {
        let (_dir, path) = fixture_v2();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("DROP TABLE part; DROP TABLE message; DROP TABLE session;")
            .unwrap();
        let rows = sessions(&conn).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(parts(&conn, &rows[0].id).unwrap().len(), 3);
        assert!(parse(&rows[1], &parts(&conn, &rows[1].id).unwrap()).is_some());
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
