use std::collections::HashMap;
use std::path::Path;
use std::result;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags, OptionalExtension};

use super::{Checkpoint, Chunk, Doc, Link, RowMoved, Upsert};
use crate::store::sqlite::{MIGRATIONS, open_reader, run_schema};
use crate::store::tasks::{self, Tasks};
use crate::text::props;

/// Inserts a link row. A note that links and embeds one target keeps one row, of kind `embed`
pub const INSERT_LINK: &str = "INSERT INTO links (src, dst, kind) VALUES (?1, ?2, ?3)
     ON CONFLICT (src, dst) DO UPDATE SET kind = 'embed' WHERE excluded.kind = 'embed'";

/**
 * Stores a token while a server holds the writer, since a server cannot hand out the first token
 * itself. It is one row in a table only SQLite holds, and SQLite's own file locks order it against
 * the server's writes. The index must exist and carry this binary's schema
 **/
pub fn put_token_beside_server(
    index_path: &Path,
    client: &str,
    hash: &str,
    expires: Option<&str>,
) -> Result<()> {
    put_token(&beside_server(index_path)?, client, hash, expires)
}

/// Deletes a token while a server holds the writer, the same way `put_token_beside_server` adds one
pub fn delete_token_beside_server(index_path: &Path, client: &str) -> Result<bool> {
    delete_token(&beside_server(index_path)?, client)
}

fn beside_server(index_path: &Path) -> Result<Connection> {
    open_reader(index_path)?;
    let conn = Connection::open_with_flags(index_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .with_context(|| format!("open {}", index_path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if usize::try_from(version).ok() != Some(MIGRATIONS.len()) {
        bail!(
            "index schema {version} is not this binary's ({})",
            MIGRATIONS.len()
        );
    }
    Ok(conn)
}

pub(super) fn log_use(conn: &Connection, path: &str, kind: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO uses (ts, path, kind) VALUES (datetime('now'), ?1, ?2)",
        rusqlite::params![path, kind],
    )?;
    Ok(())
}

pub(super) fn upsert_doc(conn: &Connection, cmd: &Upsert) -> Result<i64> {
    let tx = conn.unchecked_transaction()?;
    if cmd.keep_newer {
        let rev: Option<i64> = tx
            .query_row(
                "SELECT rev FROM docs WHERE path = ?1",
                [&cmd.doc.path],
                |row| row.get(0),
            )
            .optional()?;
        if rev.is_some_and(|rev| rev >= cmd.doc.rev) {
            return Err(RowMoved.into());
        }
    }

    let id = write_doc(
        &tx,
        &cmd.doc,
        &cmd.chunks,
        &cmd.links,
        &cmd.tasks,
        cmd.event.as_ref(),
    )?;
    tx.commit()?;
    Ok(id)
}

/// Writes a doc row with its chunks, links and tasks inside the caller's transaction
pub(crate) fn write_doc(
    tx: &Connection,
    doc: &Doc,
    chunks: &[Chunk],
    links: &[Link],
    tasks: &Tasks,
    event: Option<&(String, String)>,
) -> Result<i64> {
    let existing: Option<i64> = tx
        .query_row("SELECT id FROM docs WHERE path = ?", [&doc.path], |row| {
            row.get(0)
        })
        .optional()?;
    let id = if let Some(id) = existing {
        tx.execute(
            "UPDATE docs SET hash = ?1, rev = ?2, title = ?3, type = ?4, scope = ?5, project = ?6,
             status = ?7, created = ?8, updated = ?9, agent = ?10, source = ?11, name = ?12,
             always = ?13
             WHERE id = ?14",
            rusqlite::params![
                doc.hash,
                doc.rev,
                doc.title,
                doc.doc_type,
                doc.scope,
                doc.project,
                doc.status,
                doc.created,
                doc.updated,
                doc.agent,
                doc.source,
                doc.name,
                doc.always,
                id,
            ],
        )?;
        tx.execute("DELETE FROM links WHERE src = ?", [id])?;
        id
    } else {
        tx.execute(
            "INSERT INTO docs (path, hash, rev, title, type, scope, project, status, created, updated, agent, source, name, always)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            rusqlite::params![
                doc.path,
                doc.hash,
                doc.rev,
                doc.title,
                doc.doc_type,
                doc.scope,
                doc.project,
                doc.status,
                doc.created,
                doc.updated,
                doc.agent,
                doc.source,
                doc.name,
                doc.always,
            ],
        )?;
        tx.last_insert_rowid()
    };
    props::store(tx, id, &doc.props)?;
    replace_chunks(tx, id, chunks)?;
    for link in links {
        tx.execute(
            INSERT_LINK,
            rusqlite::params![id, link.dst, link.stored_kind()],
        )?;
    }
    tasks::store(tx, id, tasks)?;
    if let Some((kind, payload)) = event {
        insert_event(tx, kind, payload)?;
    }
    Ok(id)
}

/// A stored chunk: id, ordinal, heading and byte offset
type OldChunk = (i64, i64, Option<String>, Option<i64>);

/**
 * Keeps each chunk whose text is still in the doc, with its id and so its vector, and inserts only
 * the new texts. A kept chunk that moves first takes a negative ordinal, because `(doc_id,
 * ordinal)` is unique and two kept chunks can swap places
 **/
pub(crate) fn replace_chunks(tx: &Connection, doc_id: i64, chunks: &[Chunk]) -> Result<()> {
    let mut old: HashMap<String, Vec<OldChunk>> = HashMap::new();
    {
        let mut stmt = tx.prepare(
            "SELECT id, ordinal, heading, text, byte_start FROM chunks
             WHERE doc_id = ?1 ORDER BY ordinal DESC",
        )?;
        let rows = stmt.query_map([doc_id], |row| {
            Ok((
                (
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<i64>>(4)?,
                ),
                row.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (chunk, text) = row?;
            old.entry(text).or_default().push(chunk);
        }
    }
    let mut kept = Vec::new();
    let mut fresh = Vec::new();
    for chunk in chunks {
        match old.get_mut(&chunk.text).and_then(Vec::pop) {
            Some(row) => kept.push((row, chunk)),
            None => fresh.push(chunk),
        }
    }
    for (id, ..) in old.into_values().flatten() {
        tx.execute("DELETE FROM chunks WHERE id = ?1", [id])?;
    }
    let moved: Vec<_> = kept
        .iter()
        .filter(|((_, ordinal, heading, _), chunk)| {
            *ordinal != chunk.ordinal || *heading != chunk.heading
        })
        .collect();
    for ((id, ..), chunk) in &moved {
        tx.execute(
            "UPDATE chunks SET ordinal = ?1 WHERE id = ?2",
            rusqlite::params![-1 - chunk.ordinal, id],
        )?;
    }
    for ((id, ..), chunk) in &moved {
        tx.execute(
            "UPDATE chunks SET ordinal = ?1, heading = ?2 WHERE id = ?3",
            rusqlite::params![chunk.ordinal, chunk.heading, id],
        )?;
    }
    for ((id, _, _, start), chunk) in &kept {
        if *start != chunk.start {
            tx.execute(
                "UPDATE chunks SET byte_start = ?1 WHERE id = ?2",
                rusqlite::params![chunk.start, id],
            )?;
        }
    }
    for chunk in fresh {
        tx.execute(
            "INSERT INTO chunks (doc_id, ordinal, heading, text, byte_start)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                doc_id,
                chunk.ordinal,
                chunk.heading,
                chunk.text,
                chunk.start
            ],
        )?;
    }
    Ok(())
}

pub(super) fn delete_doc(conn: &Connection, path: &str) -> Result<Option<i64>> {
    let tx = conn.unchecked_transaction()?;
    let id = remove_doc(&tx, path)?;
    tx.commit()?;
    Ok(id)
}

/// Deletes the doc at `path` inside the caller's transaction, and returns its id
pub(crate) fn remove_doc(tx: &Connection, path: &str) -> Result<Option<i64>> {
    let id: Option<i64> = tx
        .query_row("SELECT id FROM docs WHERE path = ?", [path], |row| {
            row.get(0)
        })
        .optional()?;
    if let Some(id) = id {
        tx.execute("DELETE FROM docs WHERE id = ?", [id])?;
        // Every removed row leaves a trace, so a path that drops rows by mistake shows in `events`
        insert_event(
            tx,
            "delete",
            &serde_json::json!({ "path": path }).to_string(),
        )?;
    }
    Ok(id)
}

pub(super) fn set_links(conn: &Connection, src: i64, links: &[Link]) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    write_links(&tx, src, links)?;
    tx.commit()?;
    Ok(())
}

/// Replaces the links of `src` inside the caller's transaction
pub(crate) fn write_links(tx: &Connection, src: i64, links: &[Link]) -> Result<()> {
    tx.execute("DELETE FROM links WHERE src = ?", [src])?;
    for link in links {
        tx.execute(
            INSERT_LINK,
            rusqlite::params![src, link.dst, link.stored_kind()],
        )?;
    }
    Ok(())
}

pub(super) fn log_query(conn: &Connection, query: &str, args: &str, hit_count: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO queries (ts, query, args, hit_count) VALUES (datetime('now'), ?1, ?2, ?3)",
        rusqlite::params![query, args, hit_count],
    )?;
    Ok(())
}

pub(crate) fn insert_event(conn: &Connection, kind: &str, payload: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO events (ts, kind, payload) VALUES (datetime('now'), ?1, ?2)",
        rusqlite::params![kind, payload],
    )?;
    Ok(())
}

pub(super) fn put_token(
    conn: &Connection,
    client: &str,
    hash: &str,
    expires: Option<&str>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO tokens (client, hash, created, expires)
         VALUES (?1, ?2, datetime('now'), datetime('now', ?3))
         ON CONFLICT(client) DO UPDATE SET hash = excluded.hash, created = excluded.created,
             expires = excluded.expires, last_used = NULL",
        rusqlite::params![client, hash, expires],
    )?;
    Ok(())
}

pub(super) fn delete_token(conn: &Connection, client: &str) -> Result<bool> {
    Ok(conn.execute("DELETE FROM tokens WHERE client = ?1", [client])? > 0)
}

// A queued touch that finds the day already written changes nothing
pub(super) fn touch_token(conn: &Connection, hash: &str) -> Result<()> {
    conn.execute(
        "UPDATE tokens SET last_used = date('now')
         WHERE hash = ?1 AND (last_used IS NULL OR last_used < date('now'))",
        [hash],
    )?;
    Ok(())
}

pub(super) fn replace_dst(
    index: &Connection,
    personal: &Connection,
    from: &str,
    to: &str,
) -> Result<()> {
    for conn in [index, personal] {
        let tx = conn.unchecked_transaction()?;
        move_dst(&tx, from, to)?;
        tx.commit()?;
    }
    Ok(())
}

/// Points every link at `from` to `to` inside the caller's transaction on one database
pub(crate) fn move_dst(tx: &Connection, from: &str, to: &str) -> Result<()> {
    tx.execute(
        "UPDATE OR IGNORE links SET dst = ?1 WHERE dst = ?2",
        [to, from],
    )?;
    tx.execute("DELETE FROM links WHERE dst = ?", [from])?;
    Ok(())
}

pub(crate) fn read_checkpoint(
    conn: &Connection,
    source: &str,
    external_id: &str,
) -> Result<Option<Checkpoint>> {
    get_checkpoint(conn, source, external_id)
}

pub(super) fn get_checkpoint(
    conn: &Connection,
    source: &str,
    external_id: &str,
) -> Result<Option<Checkpoint>> {
    conn.query_row(
        "SELECT hash, mtime FROM checkpoints WHERE source = ?1 AND external_id = ?2",
        [source, external_id],
        |row| {
            Ok(Checkpoint {
                hash: row.get(0)?,
                mtime: row.get(1)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

pub(super) fn set_checkpoint(
    conn: &Connection,
    source: &str,
    external_id: &str,
    hash: &str,
    mtime: i64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO checkpoints (source, external_id, hash, mtime)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (source, external_id) DO UPDATE SET hash = excluded.hash, mtime = excluded.mtime",
        rusqlite::params![source, external_id, hash, mtime],
    )?;
    Ok(())
}

pub(super) fn get_key(conn: &Connection, key: &str) -> Result<Option<(String, String)>> {
    run_schema(|| {
        conn.query_row(
            "SELECT kind, result FROM idempotency WHERE key = ?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
    })
    .map_err(Into::into)
}

/// How long a settled key replays its result, after that a retry with the key writes again
const KEY_KEPT: &str = "-30 days";

/// How often the writer loop prunes keys, since the query scans the table and a write must not pay for it
pub(super) const PRUNE_EVERY: Duration = Duration::from_secs(60);

/// Drops the 100 oldest settled keys past `KEY_KEPT`, so the table stops growing. The writer loop runs it
/// at most once per `PRUNE_EVERY`, never inside a write
pub(crate) fn prune_keys(conn: &Connection) -> Result<()> {
    // Filtered before the limit, so abandoned claims at the head never hide the settled keys behind them
    run_schema(|| {
        conn.execute(
            "DELETE FROM idempotency WHERE rowid IN (SELECT rowid FROM idempotency
             WHERE result != '' AND created < datetime('now', ?1) ORDER BY rowid LIMIT 100)",
            [KEY_KEPT],
        )
    })?;
    Ok(())
}

// A claim from the write's own job holds an empty result, and the result fills it in after
pub(super) fn put_key(conn: &Connection, key: &str, kind: &str, result: &str) -> Result<()> {
    run_schema(|| {
        conn.execute(
            "INSERT INTO idempotency (key, kind, result, created) VALUES (?1, ?2, ?3, datetime('now'))
             ON CONFLICT (key) DO UPDATE SET result = excluded.result, claim = ''
             WHERE idempotency.result = '' AND idempotency.kind = excluded.kind",
            rusqlite::params![key, kind, result],
        )
    })?;
    Ok(())
}

pub(crate) fn list_checkpoints(
    conn: &Connection,
    source: &str,
) -> Result<Vec<(String, Checkpoint)>> {
    let mut stmt = conn.prepare(
        "SELECT external_id, hash, mtime FROM checkpoints WHERE source = ?1 ORDER BY external_id",
    )?;
    let rows = stmt.query_map([source], |row| {
        Ok((
            row.get::<_, String>(0)?,
            Checkpoint {
                hash: row.get(1)?,
                mtime: row.get(2)?,
            },
        ))
    })?;
    rows.collect::<result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;
    use crate::store::catalog::Changed;
    use crate::store::db::tests::{Fixture, chunk, count, doc, matches};
    use crate::store::db::{Writer, open_write};
    use crate::store::sqlite::Db;

    #[test]
    fn upsert_commits_doc_chunks_and_fts_in_one_transaction() {
        let fx = Fixture::new();
        fx.writer
            .upsert_doc(
                Db::Index,
                doc("notes/a.md"),
                vec![chunk(0, "hello café"), chunk(1, "build_full_context")],
                vec![Link {
                    dst: "notes/b.md".into(),
                    embed: false,
                }],
            )
            .unwrap();
        let conn = open_reader(&fx.index).unwrap();
        assert_eq!(count(&conn, "docs"), 1);
        assert_eq!(count(&conn, "chunks"), 2);
        assert_eq!(count(&conn, "links"), 1);
        assert_eq!(matches(&conn, "chunks_fts", "cafe"), 1);
        assert_eq!(matches(&conn, "chunks_tri", "build_full"), 1);
        assert_eq!(count(&open_reader(&fx.personal).unwrap(), "docs"), 0);

        fx.writer
            .upsert_doc(
                Db::Personal,
                Doc {
                    scope: "personal".into(),
                    ..doc("personal/me.md")
                },
                vec![chunk(0, "secret note")],
                vec![],
            )
            .unwrap();
        assert_eq!(count(&open_reader(&fx.personal).unwrap(), "docs"), 1);
        assert_eq!(count(&open_reader(&fx.index).unwrap(), "docs"), 1);
    }

    #[test]
    fn pruning_drops_settled_keys_past_the_replay_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let writer = Writer::spawn(&path, &dir.path().join("personal.db")).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50)
             INSERT INTO idempotency (key, kind, result, created)
             SELECT 'old-' || i, 'remember', '{}', datetime('now', '-31 days') FROM n;
             INSERT INTO idempotency (key, kind, result, created) VALUES ('stuck', 'remember', '', datetime('now', '-31 days'));
             INSERT INTO idempotency (key, kind, result, created) VALUES ('recent', 'remember', '{}', datetime('now'));",
        )
        .unwrap();

        writer.put_key("fresh", "remember", "{}").unwrap();
        prune_keys(&conn).unwrap();
        let mut keys: Vec<String> = conn
            .prepare("SELECT key FROM idempotency ORDER BY rowid")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        keys.sort();
        assert_eq!(keys, ["fresh", "recent", "stuck"]);
    }

    /// Every keyed write scanned the whole table for old keys, about 9 ms at 100,000 rows, twice
    #[test]
    fn keyed_writes_on_a_table_of_100000_keys_never_scan_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let writer = Writer::spawn(&path, &dir.path().join("personal.db")).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100000)
             INSERT INTO idempotency (key, kind, result, created)
             SELECT 'old-' || i, 'remember', '{}', datetime('now', '-31 days') FROM n;",
        )
        .unwrap();

        for i in 0..1000 {
            writer
                .put_key(&format!("fresh-{i}"), "remember", "{}")
                .unwrap();
        }
        let old: i64 = conn
            .query_row(
                "SELECT count(*) FROM idempotency WHERE key LIKE 'old-%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(old, 100_000, "a write pruned, so it scanned the table");
    }

    /// Only the 100 lowest rowids were looked at, so abandoned claims there stopped every prune
    #[test]
    fn settled_keys_behind_100_old_pending_claims_are_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let writer = Writer::spawn(&path, &dir.path().join("personal.db")).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100)
             INSERT INTO idempotency (key, kind, result, created)
             SELECT 'stuck-' || i, 'remember', '', datetime('now', '-40 days') FROM n;
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20)
             INSERT INTO idempotency (key, kind, result, created)
             SELECT 'old-' || i, 'remember', '{}', datetime('now', '-31 days') FROM n;",
        )
        .unwrap();

        writer.put_key("fresh", "remember", "{}").unwrap();
        prune_keys(&conn).unwrap();
        let (stuck, old): (i64, i64) = conn
            .query_row(
                "SELECT count(*) FILTER (WHERE key LIKE 'stuck-%'), count(*) FILTER (WHERE key LIKE 'old-%') FROM idempotency",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((stuck, old), (100, 0));
    }

    #[test]
    fn failed_upsert_leaves_the_previous_rows() {
        let fx = Fixture::new();
        let err = fx
            .writer
            .upsert_doc(
                Db::Index,
                doc("notes/a.md"),
                vec![chunk(0, "one"), chunk(0, "two")],
                vec![],
            )
            .unwrap_err();
        assert!(err.to_string().contains("UNIQUE"), "{err:#}");
        let conn = open_reader(&fx.index).unwrap();
        assert_eq!(count(&conn, "docs"), 0);
        assert_eq!(count(&conn, "chunks"), 0);
        assert_eq!(count(&conn, "chunks_fts"), 0);

        fx.writer
            .upsert_doc(
                Db::Index,
                doc("notes/a.md"),
                vec![chunk(0, "hello world")],
                vec![],
            )
            .unwrap();
        let err = fx
            .writer
            .upsert_doc(
                Db::Index,
                doc("notes/a.md"),
                vec![chunk(0, "x"), chunk(0, "y")],
                vec![],
            )
            .unwrap_err();
        assert!(err.to_string().contains("UNIQUE"), "{err:#}");
        let conn = open_reader(&fx.index).unwrap();
        assert_eq!(count(&conn, "docs"), 1);
        assert_eq!(count(&conn, "chunks"), 1);
        assert_eq!(matches(&conn, "chunks_fts", "hello"), 1);
        assert_eq!(matches(&conn, "chunks_fts", "x"), 0);
    }

    #[test]
    fn a_token_added_beside_the_server_waits_for_the_writer_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let conn = open_write(&path, Changed::default()).unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        let before: i64 = tx
            .query_row("SELECT COUNT(*) FROM tokens", [], |row| row.get(0))
            .unwrap();
        assert_eq!(before, 0);

        let beside = thread::spawn(move || put_token_beside_server(&path, "laptop", "h1", None));
        thread::sleep(Duration::from_millis(200));
        put_token(&tx, "server", "h2", None).unwrap();
        tx.commit().unwrap();
        beside.join().unwrap().unwrap();
        let after: i64 = conn
            .query_row("SELECT COUNT(*) FROM tokens", [], |row| row.get(0))
            .unwrap();
        assert_eq!(after, 2);
    }

    #[test]
    fn delete_doc_removes_chunks_fts_and_links() {
        let fx = Fixture::new();
        fx.writer
            .upsert_doc(
                Db::Index,
                doc("notes/a.md"),
                vec![chunk(0, "hello café")],
                vec![Link {
                    dst: "notes/b.md".into(),
                    embed: false,
                }],
            )
            .unwrap();
        let id = fx.writer.delete_doc(Db::Index, "notes/a.md").unwrap();
        assert_eq!(id, Some(1));
        let conn = open_reader(&fx.index).unwrap();
        assert_eq!(count(&conn, "docs"), 0);
        assert_eq!(count(&conn, "chunks"), 0);
        assert_eq!(count(&conn, "chunks_fts"), 0);
        assert_eq!(count(&conn, "links"), 0);
        let logged: String = conn
            .query_row(
                "SELECT payload FROM events WHERE kind = 'delete'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            logged, r#"{"path":"notes/a.md"}"#,
            "a delete leaves an event"
        );
        assert_eq!(fx.writer.delete_doc(Db::Index, "notes/a.md").unwrap(), None);
        assert_eq!(
            count(&conn, "events"),
            1,
            "deleting a missing doc logs nothing"
        );
    }

    #[test]
    fn checkpoints_round_trip_and_overwrite() {
        let fx = Fixture::new();
        assert_eq!(
            fx.writer.get_checkpoint("claude-memory", "a/b.md").unwrap(),
            None
        );
        fx.writer
            .set_checkpoint("claude-memory", "a/b.md", "h1".into(), 10)
            .unwrap();
        assert_eq!(
            fx.writer.get_checkpoint("claude-memory", "a/b.md").unwrap(),
            Some(Checkpoint {
                hash: "h1".into(),
                mtime: 10,
            })
        );
        fx.writer
            .set_checkpoint("claude-memory", "a/b.md", "h2".into(), 20)
            .unwrap();
        assert_eq!(
            fx.writer.get_checkpoint("claude-memory", "a/b.md").unwrap(),
            Some(Checkpoint {
                hash: "h2".into(),
                mtime: 20,
            })
        );
        assert_eq!(count(&open_reader(&fx.index).unwrap(), "checkpoints"), 1);
        assert_eq!(count(&open_reader(&fx.personal).unwrap(), "checkpoints"), 0);
    }
}
