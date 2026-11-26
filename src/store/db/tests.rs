use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;

use super::embed::unpack_i8;
use super::*;
use crate::ml::device::Device;
use crate::ml::embed::{Embedder, HashEmbedder};
use crate::read::search::BACKREFS;
use crate::store::jobs::{JobView, VECTOR_COUNT};
use crate::store::scrub::{BUSY_FOR, ROWS, hooks};
use crate::store::sqlite::{READER_STATEMENTS, live_statements, reader};
use crate::store::vector::hold;
use crate::testing::{self, NO_WAIT};
use crate::text::props::Props;

pub(super) const TEST_DIM: i32 = 8;

pub(super) struct Fixture {
    pub(super) writer: Writer,
    pub(super) index: PathBuf,
    pub(super) personal: PathBuf,
    _dir: tempfile::TempDir,
}

impl Fixture {
    pub(super) fn new() -> Self {
        Self::with_embedder(None)
    }

    pub(super) fn with_embedder(embedder: Option<Box<dyn Embedder>>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("index.db");
        let personal = dir.path().join("personal.db");
        let writer = Writer::spawn_with(&index, &personal, embedder, None, None).unwrap();
        Self {
            writer,
            index,
            personal,
            _dir: dir,
        }
    }
}

pub(super) fn hash_embedder(model: &str, device: Device) -> Box<dyn Embedder> {
    Box::new(HashEmbedder::new(model, TEST_DIM, device))
}

pub(super) fn wait_for_active(path: &Path, model: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let conn = open_reader(path).unwrap();
        let active: Option<String> = conn
            .query_row(
                "SELECT active_model FROM embed_state WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);
        if active.as_deref() == Some(model) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "embed_state did not flip to {model}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn doc(path: &str) -> Doc {
    Doc {
        path: path.into(),
        hash: "h".into(),
        rev: 1,
        title: "Title".into(),
        doc_type: "doc".into(),
        scope: "global".into(),
        project: None,
        status: "active".into(),
        created: None,
        updated: None,
        agent: None,
        source: None,
        name: None,
        always: false,
        props: Props::default(),
    }
}

pub(super) fn chunk(ordinal: i64, text: &str) -> Chunk {
    Chunk {
        ordinal,
        heading: None,
        text: text.into(),
        start: None,
    }
}

pub(super) fn count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

pub(super) fn matches(conn: &Connection, table: &str, query: &str) -> i64 {
    conn.query_row(
        &format!("SELECT COUNT(*) FROM {table} WHERE {table} MATCH ?1"),
        [query],
        |row| row.get(0),
    )
    .unwrap()
}

fn table_sql(conn: &Connection, name: &str) -> String {
    conn.query_row(
        "SELECT sql FROM sqlite_master WHERE name = ?1",
        [name],
        |row| row.get(0),
    )
    .unwrap()
}

pub(super) fn vector_count(path: &Path, model: &str) -> i64 {
    open_reader(path)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM vectors WHERE model = ?1",
            [model],
            |row| row.get(0),
        )
        .unwrap()
}

pub(super) fn wait_for_vectors(path: &Path, model: &str, n: i64) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if vector_count(path, model) == n {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {n} {model} vectors"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn vector_rows(path: &Path, model: &str) -> Vec<(i64, Vec<i8>)> {
    let conn = open_reader(path).unwrap();
    let mut stmt = conn
        .prepare("SELECT chunk_id, vec FROM vectors WHERE model = ?1 ORDER BY chunk_id")
        .unwrap();
    stmt.query_map([model], |row| {
        Ok((row.get::<_, i64>(0)?, unpack_i8(&row.get::<_, Vec<u8>>(1)?)))
    })
    .unwrap()
    .map(|row| row.unwrap())
    .collect()
}

#[test]
fn schema_is_applied_to_both_files() {
    let fx = Fixture::new();
    for path in [&fx.index, &fx.personal] {
        let conn = open_reader(path).unwrap();
        let version: i32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 17);
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        for table in [
            "docs",
            "chunks",
            "chunks_fts",
            "chunks_tri",
            "session_fts",
            "links",
            "checkpoints",
            "events",
            "ledger",
            "tokens",
            "queries",
            "uses",
            "vectors",
            "embed_state",
            "idempotency",
        ] {
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "{table}");
        }
        for table in ["chunks_fts", "session_fts"] {
            let fts = table_sql(&conn, table);
            assert!(fts.contains("unicode61"), "{fts}");
            assert!(fts.contains("remove_diacritics 2"), "{fts}");
        }
        let tri = table_sql(&conn, "chunks_tri");
        assert!(tri.contains("trigram"), "{tri}");
        assert!(tri.contains("remove_diacritics 1"), "{tri}");
    }
}

#[test]
fn link_and_vector_lookups_use_their_index() {
    let fx = Fixture::new();
    let conn = open_reader(&fx.index).unwrap();
    for (sql, index) in [
        (BACKREFS, "links_dst"),
        (
            "UPDATE OR IGNORE links SET dst = ?1 WHERE dst = ?2",
            "links_dst",
        ),
        ("DELETE FROM links WHERE dst = ?", "links_dst"),
        (VECTOR_COUNT, "vectors_model"),
    ] {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let params = vec!["a"; stmt.parameter_count()];
        let plan: Vec<String> = stmt
            .query_map(rusqlite::params_from_iter(params), |row| row.get(3))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(
            plan.iter().any(|step| step.contains(index)),
            "{sql}: {plan:?}"
        );
    }
}

#[test]
fn migrating_clears_session_rows_an_older_schema_wrote() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.db");
    let mut conn = Connection::open(&path).unwrap();
    configure_write(&mut conn).unwrap();
    for (version, sql) in MIGRATIONS.iter().enumerate().take(4) {
        conn.execute_batch(sql).unwrap();
        conn.pragma_update(None, "user_version", i32::try_from(version).unwrap() + 1)
            .unwrap();
    }
    conn.execute_batch(
        "INSERT INTO docs (id, path, hash, type, scope) VALUES (1, 'sessions/claude/a.md', 'h', 'session', 'project');
         INSERT INTO docs (id, path, hash, type, scope) VALUES (2, 'notes/a.md', 'h', 'note', 'global');
         INSERT INTO chunks (id, doc_id, ordinal, text) VALUES (1, 1, 0, 'build_full_context');
         INSERT INTO chunks (id, doc_id, ordinal, text) VALUES (2, 2, 0, 'build_full_context');
         INSERT INTO vectors (chunk_id, model, dim, vec) VALUES (1, 'm', 2, x'0001');
         INSERT INTO vectors (chunk_id, model, dim, vec) VALUES (2, 'm', 2, x'0001');",
    )
    .unwrap();
    assert_eq!(matches(&conn, "chunks_tri", "build_full"), 2);

    migrate(&conn).unwrap();

    assert_eq!(matches(&conn, "chunks_fts", "build_full_context"), 1);
    assert_eq!(matches(&conn, "session_fts", "build_full_context"), 1);
    assert_eq!(matches(&conn, "chunks_tri", "build_full"), 1);
    assert_eq!(count(&conn, "vectors"), 1);
    let chunk_id: i64 = conn
        .query_row("SELECT chunk_id FROM vectors", [], |row| row.get(0))
        .unwrap();
    assert_eq!(chunk_id, 2);
}

const OLD_CLAIM: &str = "ghp_claimtextthatmustgo";

/// An index the old 013 brought to 13 with no `secure_delete`, so claim text sits in free pages
fn old_claim_index(dir: &Path) -> PathBuf {
    old_claim_index_with(dir, 200)
}

/// The same index with about `pages` free pages of old text, which the scrub must fill
fn old_claim_index_with(dir: &Path, pages: usize) -> PathBuf {
    let path = dir.join("index.db");
    let old = Connection::open(&path).unwrap();
    old.execute_batch("PRAGMA journal_mode = WAL; PRAGMA secure_delete = OFF;")
        .unwrap();
    for (version, sql) in MIGRATIONS.iter().enumerate().take(12) {
        old.execute_batch(sql).unwrap();
        old.pragma_update(None, "user_version", i32::try_from(version).unwrap() + 1)
            .unwrap();
    }
    let note = format!("{OLD_CLAIM}\n").repeat(500);
    for (key, result) in [("pending", ""), ("settled", "{}"), ("released", "")] {
        let claim = serde_json::json!({"files": ["a.md"], "after": "h", "added": note});
        old.execute(
            "INSERT INTO idempotency (key, kind, result, created, claim) VALUES (?1, 'note_create', ?2, datetime('now'), ?3)",
            rusqlite::params![key, result, claim.to_string()],
        )
        .unwrap();
    }
    old.execute("DELETE FROM idempotency WHERE key = 'released'", [])
        .unwrap();
    old.execute_batch(MIGRATIONS[12]).unwrap();
    old.pragma_update(None, "user_version", 13).unwrap();
    let page = format!("{OLD_CLAIM} ").repeat(160);
    let tx = old.unchecked_transaction().unwrap();
    tx.execute_batch("CREATE TABLE old_pages (text TEXT)")
        .unwrap();
    for _ in 0..pages {
        tx.execute("INSERT INTO old_pages VALUES (?1)", [&page])
            .unwrap();
    }
    tx.execute_batch("DROP TABLE old_pages").unwrap();
    tx.commit().unwrap();
    drop(old);
    assert!(holds_old_claim(&path), "the fixture lost its old text");
    path
}

fn holds_old_claim(path: &Path) -> bool {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    [path.to_path_buf(), PathBuf::from(wal)].iter().any(|file| {
        let bytes = fs::read(file).unwrap_or_default();
        bytes
            .windows(OLD_CLAIM.len())
            .any(|w| w == OLD_CLAIM.as_bytes())
    })
}

fn scrubbed(path: &Path) -> bool {
    open_reader(path)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM scrubs WHERE name = 'claims'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
        == 1
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "{what} never happened");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn an_index_the_old_013_left_loses_its_claim_text_after_start() {
    let dir = tempfile::tempdir().unwrap();
    let path = old_claim_index(dir.path());

    let writer = Writer::spawn(&path, &dir.path().join("personal.db")).unwrap();
    assert!(
        scrubbed(&dir.path().join("personal.db")),
        "a fresh file waits for nothing"
    );
    writer.scrub();
    wait_until("the scrub", || scrubbed(&path));
    drop(writer);

    assert!(!holds_old_claim(&path));
    let pending: String = open_reader(&path)
        .unwrap()
        .query_row(
            "SELECT claim FROM idempotency WHERE key = 'pending'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let pending: serde_json::Value = serde_json::from_str(&pending).unwrap();
    assert_eq!(
        pending,
        serde_json::json!({"files": ["a.md"], "after": "h"})
    );
}

fn scrub_failed(writer: &Writer) -> bool {
    writer
        .jobs()
        .snapshot(0)
        .0
        .get("scrub")
        .is_some_and(|job| job.last_error.is_some())
}

fn events(path: &Path, kind: &str) -> i64 {
    open_reader(path)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM events WHERE kind = ?1",
            [kind],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn a_failed_scrub_runs_again_on_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let path = old_claim_index(dir.path());
    let personal = dir.path().join("personal.db");
    // Rows cannot go into a view
    Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE VIEW scrub_fill AS SELECT 1 AS b")
        .unwrap();

    let writer = Writer::spawn(&path, &personal).unwrap();
    writer.scrub();
    wait_until("the failure", || scrub_failed(&writer));
    drop(writer);
    assert!(!scrubbed(&path));
    assert!(holds_old_claim(&path));

    Connection::open(&path)
        .unwrap()
        .execute_batch("DROP VIEW scrub_fill")
        .unwrap();
    let writer = Writer::spawn(&path, &personal).unwrap();
    writer.scrub();
    wait_until("the scrub", || scrubbed(&path));
    drop(writer);
    assert!(!holds_old_claim(&path));
}

/// The swap renamed the table and left its indexes on the old one, which was then dropped
#[test]
fn the_scrub_swap_keeps_every_index_of_idempotency() {
    let dir = tempfile::tempdir().unwrap();
    let path = old_claim_index(dir.path());
    Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE INDEX idempotency_created ON idempotency (created)")
        .unwrap();

    let writer = Writer::spawn(&path, &dir.path().join("personal.db")).unwrap();
    writer.scrub();
    wait_until("the scrub", || scrubbed(&path));
    drop(writer);

    let sql: String = open_reader(&path)
        .unwrap()
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = 'idempotency_created'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(sql.contains("ON idempotency "), "{sql}");
}

/// An earlier copy back held every write until it had written the whole file and checkpointed it
#[test]
fn a_write_during_the_scrub_of_a_large_index_never_waits() {
    let dir = tempfile::tempdir().unwrap();
    let path = old_claim_index_with(dir.path(), 8000);
    let pause = hold::set(format!("scrub-step:{}", testing::real(&path).display()));

    let writer = Writer::spawn(&path, &dir.path().join("personal.db")).unwrap();
    writer.scrub();
    pause.wait_reached();
    pause.release();
    let started = Instant::now();
    writer.log_event(Db::Index, "test", "{}").unwrap();
    assert!(
        started.elapsed() < NO_WAIT,
        "a write waited {:?} on the scrub",
        started.elapsed()
    );
    assert!(!scrubbed(&path), "the write did not land during the scrub");
    wait_until("the scrub", || scrubbed(&path));
    drop(writer);

    assert!(!holds_old_claim(&path));
    assert_eq!(events(&path, "test"), 1);
}

/// With an earlier copy back, steady writes made every copy stale, so a full copy ran every 10 minutes for good
#[test]
fn the_scrub_ends_beside_a_write_every_second() {
    let dir = tempfile::tempdir().unwrap();
    let path = old_claim_index_with(dir.path(), 2000);
    let writer = Writer::spawn(&path, &dir.path().join("personal.db")).unwrap();
    let (stop, stopped) = mpsc::channel::<()>();
    let writes = {
        let writer = writer.clone();
        thread::spawn(move || {
            let mut written = 0;
            // A dropped sender, from a test that panics, stops the writes too
            while let Err(mpsc::RecvTimeoutError::Timeout) =
                stopped.recv_timeout(Duration::from_secs(1))
            {
                writer.log_event(Db::Index, "test", "{}").unwrap();
                written += 1;
            }
            written
        })
    };
    writer.scrub();
    wait_until("the scrub", || scrubbed(&path));
    drop(stop);
    let written = writes.join().unwrap();
    assert!(!scrub_failed(&writer));
    drop(writer);

    assert!(!holds_old_claim(&path));
    assert_eq!(events(&path, "test"), written);
}

fn scrub_view(writer: &Writer) -> JobView {
    writer
        .jobs()
        .snapshot(0)
        .0
        .remove("scrub")
        .unwrap_or_default()
}

/// An earlier rebuild rewrote the whole table in one writer transaction
#[test]
fn no_scrub_step_takes_long_on_a_table_of_100000_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = old_claim_index(dir.path());
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100000)
             INSERT INTO idempotency (key, kind, result, created) SELECT 'bulk-' || i, 'remember', '{}', datetime('now') FROM n;",
        )
        .unwrap();

    let writer = Writer::spawn(&path, &dir.path().join("personal.db")).unwrap();
    writer.scrub();
    let started = Instant::now();
    writer.log_event(Db::Index, "test", "{}").unwrap();
    assert!(started.elapsed() < NO_WAIT);
    // Keys written while the copy fills reach it through the triggers
    let mut written = 0;
    let deadline = Instant::now() + Duration::from_secs(60);
    while !scrubbed(&path) {
        assert!(Instant::now() < deadline, "the scrub never happened");
        writer
            .put_key(&format!("during-{written}"), "remember", "{}")
            .unwrap();
        written += 1;
        thread::sleep(Duration::from_millis(20));
    }
    drop(writer);

    // One step moves at most ROWS rows, and the copy and the clear each touch every row,
    // so either phase run in one transaction would drop the total below twice the row bound
    let steps = hooks::steps(&path);
    assert!(
        steps >= 2 * (100_000 / usize::try_from(ROWS).unwrap()),
        "the scrub took {steps} steps"
    );
    assert!(!holds_old_claim(&path));
    let keys: i64 = open_reader(&path)
        .unwrap()
        .query_row("SELECT count(*) FROM idempotency", [], |row| row.get(0))
        .unwrap();
    assert!(written > 0, "no key was written during the scrub");
    assert_eq!(keys, 100_002 + written);
    assert_eq!(events(&path, "test"), 1);
}

/// An index the old 013 left with claim text in every part of a 5,000 row table
fn scattered_claim_index(dir: &Path) -> PathBuf {
    let path = dir.join("index.db");
    let old = Connection::open(&path).unwrap();
    old.execute_batch("PRAGMA journal_mode = WAL; PRAGMA secure_delete = OFF;")
        .unwrap();
    for (version, sql) in MIGRATIONS.iter().enumerate().take(12) {
        old.execute_batch(sql).unwrap();
        old.pragma_update(None, "user_version", i32::try_from(version).unwrap() + 1)
            .unwrap();
    }
    let tx = old.unchecked_transaction().unwrap();
    for i in 0..5000 {
        let result = if i % 3 == 0 { "" } else { "{}" };
        let claim = serde_json::json!({"files": ["a.md"], "after": "h", "added": format!("{OLD_CLAIM} {i}")});
        tx.execute(
            "INSERT INTO idempotency (key, kind, result, created, claim) VALUES (?1, 'task_add', ?2, datetime('now'), ?3)",
            rusqlite::params![format!("key-{i}"), result, claim.to_string()],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    old.execute_batch(MIGRATIONS[12]).unwrap();
    old.pragma_update(None, "user_version", 13).unwrap();
    old.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    drop(old);
    assert!(holds_old_claim(&path), "the fixture lost its old text");
    path
}

/// An earlier ranged rebuild left old text in interior pages and in the free space of live pages
#[test]
fn claim_text_spread_across_the_table_is_gone_from_the_file_once_the_scrub_marks_done() {
    let dir = tempfile::tempdir().unwrap();
    let path = scattered_claim_index(dir.path());

    let writer = Writer::spawn(&path, &dir.path().join("personal.db")).unwrap();
    writer.scrub();
    wait_until("the scrub", || scrubbed(&path));
    drop(writer);

    assert!(!holds_old_claim(&path));
    let conn = open_reader(&path).unwrap();
    let (keys, pending): (i64, i64) = conn
        .query_row(
            "SELECT count(*), count(*) FILTER (WHERE result = '') FROM idempotency",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((keys, pending), (5000, 1667));
    let tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name GLOB 'idempotency*' OR name = 'scrub_fill'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 1);
}

/// An earlier scrub wrote the free pages twice with no look at the disk
#[test]
fn a_scrub_with_less_disk_than_the_free_pages_fails_in_health_and_writes_go_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = old_claim_index(dir.path());
    let writer = Writer::spawn(&path, &dir.path().join("personal.db")).unwrap();
    hooks::set_free(&path, Some(1));

    writer.scrub();
    wait_until("the failure", || scrub_failed(&writer));
    assert!(scrub_view(&writer).last_error.is_some());
    let started = Instant::now();
    writer.log_event(Db::Index, "test", "{}").unwrap();
    assert!(started.elapsed() < NO_WAIT);
    assert!(!scrubbed(&path));

    hooks::set_free(&path, None);
    writer.scrub();
    wait_until("the scrub", || scrubbed(&path));
    drop(writer);
    assert!(!holds_old_claim(&path));
}

/// Only `Done` cleared a failure, so a retry that was moving still showed as failed
#[test]
fn a_scrub_that_progresses_after_a_failure_shows_running_in_health() {
    let dir = tempfile::tempdir().unwrap();
    let path = old_claim_index(dir.path());
    let writer = Writer::spawn(&path, &dir.path().join("personal.db")).unwrap();
    hooks::set_free(&path, Some(1));
    writer.scrub();
    wait_until("the failure", || scrub_failed(&writer));

    hooks::set_free(&path, None);
    writer.scrub();
    wait_until("the retry", || {
        let view = scrub_view(&writer);
        view.running || scrubbed(&path)
    });
    let view = scrub_view(&writer);
    assert!(view.last_error.is_none(), "{:?}", view.last_error);
    wait_until("the scrub", || scrubbed(&path));
    drop(writer);
}

/// An earlier copy back retried a held lock with no deadline while every write waited
#[test]
fn a_lock_held_elsewhere_fails_the_scrub_where_health_shows_it_and_never_holds_the_writer() {
    let dir = tempfile::tempdir().unwrap();
    let path = old_claim_index(dir.path());
    let writer = Writer::spawn(&path, &dir.path().join("personal.db")).unwrap();
    let other = Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();

    let started = Instant::now();
    writer.scrub();
    wait_until("the failure", || scrub_failed(&writer));
    assert!(
        started.elapsed() < BUSY_FOR + NO_WAIT,
        "the scrub gave up after {:?}",
        started.elapsed()
    );
    let asked = Instant::now();
    let answer = writer
        .embed_query_within("beside a held lock", NO_WAIT)
        .unwrap();
    assert!(matches!(answer, QueryVector::Unavailable));
    assert!(asked.elapsed() < NO_WAIT);
    assert!(!scrubbed(&path));

    other.execute_batch("ROLLBACK").unwrap();
    writer.log_event(Db::Index, "test", "{}").unwrap();
    writer.scrub();
    wait_until("the scrub", || scrubbed(&path));
    drop(writer);
    assert!(!holds_old_claim(&path));
}

/// The last step used TRUNCATE, which a reader holding a snapshot failed for 10 minutes
#[test]
fn a_reader_holding_a_snapshot_past_the_busy_limit_only_delays_the_scrub_without_failing_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = old_claim_index(dir.path());
    let reader = Connection::open(&path).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    reader
        .query_row("SELECT count(*) FROM sqlite_master", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    let writer = Writer::spawn(&path, &dir.path().join("personal.db")).unwrap();
    let held = Instant::now();
    writer.scrub();
    // Past `BUSY_FOR`, which fails any step but the checkpoint that a reader holds up
    thread::sleep(BUSY_FOR + Duration::from_secs(1));
    assert!(!scrubbed(&path));
    assert!(!scrub_failed(&writer));

    reader.execute_batch("ROLLBACK").unwrap();
    wait_until("the scrub", || scrubbed(&path));
    assert!(held.elapsed() < Duration::from_secs(60));
    assert!(!scrub_failed(&writer));
    assert!(!holds_old_claim(&path));
    drop(writer);
}

#[test]
fn raw_sessions_go_in_session_fts_only() {
    let fx = Fixture::new();
    fx.writer
        .upsert_doc(
            Db::Index,
            doc("sessions/claude/a.md"),
            vec![chunk(0, "hello café"), chunk(1, "build_full_context")],
            vec![],
        )
        .unwrap();
    fx.writer
        .upsert_doc(
            Db::Index,
            doc("notes/a.md"),
            vec![chunk(0, "hello café"), chunk(1, "build_full_context")],
            vec![],
        )
        .unwrap();
    let conn = open_reader(&fx.index).unwrap();
    assert_eq!(matches(&conn, "chunks_fts", "cafe"), 1);
    assert_eq!(matches(&conn, "session_fts", "cafe"), 1);
    assert_eq!(matches(&conn, "chunks_tri", "build_full"), 1);
}

#[test]
fn deleting_session_chunks_keeps_the_trigram_index_sound() {
    let fx = Fixture::new();
    for (path, text) in [
        ("notes/a.md", "build_full_context"),
        ("sessions/claude/a.md", "sessiononlytrigramtoken"),
        ("sessions/claude/b.md", "another session turn"),
    ] {
        fx.writer
            .upsert_doc(Db::Index, doc(path), vec![chunk(0, text)], vec![])
            .unwrap();
    }
    fx.writer
        .upsert_doc(
            Db::Index,
            doc("sessions/claude/a.md"),
            vec![chunk(0, "a grown session turn")],
            vec![],
        )
        .unwrap();
    fx.writer
        .delete_doc(Db::Index, "sessions/claude/b.md")
        .unwrap();
    fx.writer.delete_doc(Db::Index, "notes/a.md").unwrap();
    let conn = open_write(&fx.index, Arc::default()).unwrap();
    conn.execute(
        "INSERT INTO chunks_tri (chunks_tri) VALUES ('integrity-check')",
        [],
    )
    .unwrap();
    assert_eq!(matches(&conn, "chunks_tri", "build_full"), 0);
    assert_eq!(count(&conn, "chunks"), 1);
}

#[test]
fn readers_see_a_stable_snapshot_while_the_writer_writes() {
    let fx = Fixture::new();
    fx.writer
        .upsert_doc(
            Db::Index,
            doc("notes/a.md"),
            vec![chunk(0, "alpha")],
            vec![],
        )
        .unwrap();

    let r1 = open_reader(&fx.index).unwrap();
    let r2 = open_reader(&fx.index).unwrap();
    let tx1 = r1.unchecked_transaction().unwrap();
    let tx2 = r2.unchecked_transaction().unwrap();
    let n1: i64 = tx1
        .query_row("SELECT COUNT(*) FROM docs", [], |row| row.get(0))
        .unwrap();
    let n2: i64 = tx2
        .query_row("SELECT COUNT(*) FROM docs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(n1, 1);
    assert_eq!(n2, 1);

    fx.writer
        .upsert_doc(Db::Index, doc("notes/b.md"), vec![chunk(0, "beta")], vec![])
        .unwrap();

    let n1: i64 = tx1
        .query_row("SELECT COUNT(*) FROM docs", [], |row| row.get(0))
        .unwrap();
    let n2: i64 = tx2
        .query_row("SELECT COUNT(*) FROM docs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(n1, 1);
    assert_eq!(n2, 1);
    assert_eq!(matches(&tx1, "chunks_fts", "alpha"), 1);
    assert_eq!(matches(&tx1, "chunks_fts", "beta"), 0);

    drop(tx1);
    drop(tx2);
    assert_eq!(count(&r1, "docs"), 2);
    assert_eq!(count(&r2, "docs"), 2);
    assert_eq!(matches(&r1, "chunks_fts", "beta"), 1);
}

#[test]
fn a_session_edit_and_delete_leave_both_fts_tables_whole() {
    let fx = Fixture::new();
    let path = "sessions/claude/s1.md";
    fx.writer
        .upsert_doc(Db::Index, doc(path), vec![chunk(0, "first take")], vec![])
        .unwrap();
    fx.writer
        .upsert_doc(Db::Index, doc(path), vec![chunk(0, "second take")], vec![])
        .unwrap();
    fx.writer.delete_doc(Db::Index, path).unwrap();
    let conn = Connection::open(&fx.index).unwrap();
    for table in ["chunks_fts", "chunks_tri", "session_fts"] {
        let check = format!("INSERT INTO {table} ({table}) VALUES ('integrity-check')");
        conn.execute(&check, [])
            .unwrap_or_else(|err| panic!("{table}: {err}"));
    }
}

#[test]
fn a_reader_has_a_small_page_cache_and_a_wide_statement_cache() {
    let fx = Fixture::new();
    let conn = reader(&fx.index).unwrap();
    let pages: i64 = conn
        .query_row("PRAGMA cache_size", [], |row| row.get(0))
        .unwrap();
    assert_eq!(pages, -8192);
    let before = live_statements(&conn).len();
    for n in 0..READER_STATEMENTS + 10 {
        conn.prepare_cached(&format!("SELECT {n}")).unwrap();
    }
    assert_eq!(live_statements(&conn).len() - before, READER_STATEMENTS);
}

#[test]
fn reader_cannot_write() {
    let fx = Fixture::new();
    let conn = open_reader(&fx.index).unwrap();
    let err = conn
        .execute(
            "INSERT INTO docs (path, hash, type, scope) VALUES ('a', 'h', 'doc', 'global')",
            [],
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("readonly") || err.to_string().contains("read-only"),
        "{err}"
    );
}
