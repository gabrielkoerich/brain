//! FTS5 upkeep on the writer: secure delete on every table, and once a backlog drains, a merge of
//! each full level and a checkpoint that empties the WAL. The nightly job merges each table into
//! one segment

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::{Connection, ErrorCode, OptionalExtension};

use crate::store::jobs::Jobs;
use crate::store::sqlite::Db;

/// `journal_size_limit`, the bytes a WAL keeps after a checkpoint resets it
pub(crate) const WAL_LIMIT: i64 = 64 * 1024 * 1024;
/// Pages one merge step writes, about 1 MiB, so a command waits at most one short commit
const PAGES: i64 = 256;
/// How long the writer stays free of writes and embeds before the merge starts
const QUIET: Duration = Duration::from_secs(30);
const PACE: Duration = Duration::from_millis(10);
const POLL: Duration = Duration::from_secs(1);

/// The full-text tables of one file, past ones a swap left to clear
fn tables(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'table'
         AND sql LIKE 'CREATE VIRTUAL TABLE % USING fts5%'
         AND name NOT LIKE '%\\_old' ESCAPE '\\' ORDER BY name",
    )?;
    let names = stmt
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(names)
}

/// `PRAGMA secure_delete` zeroes free pages only, FTS5's own option takes a deleted token out of its segment
pub(crate) fn secure_delete(conn: &Connection) -> Result<()> {
    for table in tables(conn)? {
        let on: Option<i64> = conn
            .query_row(
                &format!("SELECT v FROM \"{table}_config\" WHERE k = 'secure-delete'"),
                [],
                |row| row.get(0),
            )
            .optional()?;
        if on != Some(1) {
            conn.execute(
                &format!("INSERT INTO {table} ({table}, rank) VALUES ('secure-delete', 1)"),
                [],
            )?;
        }
    }
    Ok(())
}

/// What a merge command reaches
#[derive(Clone, Copy)]
enum Depth {
    /// Only a level that is full, so a quiet gap never rewrites a table that is already one segment
    Levels,
    /// Every segment, the stepwise `optimize`
    All,
}

enum Task {
    Merge(Db, String, Depth),
    Checkpoint(Db),
}

enum Outcome {
    More,
    Done,
}

/// One step of `task`. A negative `merge` puts every segment on one level, a positive one merges only full levels
fn step(conn: &Connection, task: &Task) -> Result<Outcome> {
    match task {
        Task::Merge(_, table, depth) => {
            let pages = match depth {
                Depth::Levels => PAGES,
                Depth::All => -PAGES,
            };
            let before = conn.total_changes();
            conn.execute(
                &format!("INSERT INTO {table} ({table}, rank) VALUES ('merge', ?1)"),
                [pages],
            )?;
            // FTS5 documents a change count of 2 or more as a merge that did work
            Ok(if conn.total_changes() - before >= 2 {
                Outcome::More
            } else {
                Outcome::Done
            })
        }
        Task::Checkpoint(_) => {
            // A reader in the WAL keeps it, and the next drain tries again
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
            Ok(Outcome::Done)
        }
    }
}

fn busy(err: &anyhow::Error) -> bool {
    err.downcast_ref::<rusqlite::Error>()
        .and_then(rusqlite::Error::sqlite_error_code)
        .is_some_and(|code| matches!(code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked))
}

/**
 * Runs on the writer thread, one short commit per turn while the writer has nothing else to do.
 * `arm` starts it after a write or a drained embed queue, and a later `arm` pushes it back, so it
 * runs `QUIET` after the last of a backlog
 **/
pub(crate) struct Tidy {
    tasks: VecDeque<Task>,
    next: Instant,
    jobs: Arc<Jobs>,
}

impl Tidy {
    pub(crate) fn new(jobs: Arc<Jobs>) -> Self {
        Self {
            tasks: VecDeque::new(),
            next: Instant::now(),
            jobs,
        }
    }

    pub(crate) fn arm(&mut self, index: &Connection, personal: &Connection) {
        self.next = Instant::now() + QUIET;
        if !self.tasks.is_empty() {
            return;
        }

        self.queue(index, personal, Depth::Levels);
    }

    /// Queues the merge of every table into one segment, now, in place of the merge of full levels
    pub(crate) fn arm_all(&mut self, index: &Connection, personal: &Connection) {
        self.next = Instant::now();
        self.tasks.clear();
        self.queue(index, personal, Depth::All);
    }

    fn queue(&mut self, index: &Connection, personal: &Connection, depth: Depth) {
        for (db, conn) in [(Db::Index, index), (Db::Personal, personal)] {
            match tables(conn) {
                Ok(names) => {
                    self.tasks
                        .extend(names.into_iter().map(|name| Task::Merge(db, name, depth)));
                    self.tasks.push_back(Task::Checkpoint(db));
                }
                Err(err) => self.jobs.fail("tidy", &err, None),
            }
        }
    }

    /// How long the writer may sleep before the merge needs it
    pub(crate) fn wait(&self) -> Option<Duration> {
        self.tasks.front()?;
        Some(self.next.saturating_duration_since(Instant::now()))
    }

    pub(crate) fn poll(&mut self, index: &Connection, personal: &Connection, closing: &AtomicBool) {
        let Some(task) = self.tasks.front() else {
            return;
        };
        let now = Instant::now();
        if closing.load(Ordering::SeqCst) || now < self.next {
            return;
        }

        let conn = match task {
            Task::Merge(Db::Index, ..) | Task::Checkpoint(Db::Index) => index,
            Task::Merge(Db::Personal, ..) | Task::Checkpoint(Db::Personal) => personal,
        };
        // No busy wait, so a lock held elsewhere never stalls the writer
        let result = conn
            .busy_timeout(Duration::ZERO)
            .map_err(anyhow::Error::from)
            .and_then(|()| step(conn, task));
        if let Err(err) = conn.busy_timeout(Duration::from_secs(5)) {
            self.jobs.fail("tidy", &err.into(), None);
        }
        match result {
            Ok(Outcome::More) => {
                self.jobs.running("tidy");
                self.next = Instant::now() + PACE;
            }
            Ok(Outcome::Done) => {
                self.tasks.pop_front();
                self.next = Instant::now() + PACE;
                if self.tasks.is_empty() {
                    self.jobs.ok("tidy");
                }
            }
            Err(err) if busy(&err) => self.next = now + POLL,
            Err(err) => {
                eprintln!("tidy fts: {err:#}");
                self.jobs.fail("tidy", &err, None);
                self.tasks.pop_front();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;
    use std::{fs, thread};

    use super::*;
    use crate::store::db;
    use crate::testing::NO_WAIT;

    /// A fresh index with its schema, the way the writer opens it
    fn fresh(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA secure_delete = ON;")
            .unwrap();
        db::migrate(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO docs (id, path, hash, type, scope) VALUES
                 (1, 'vault/n.md', 'h', 'note', 'global'),
                 (2, 'sessions/claude/s.md', 'h', 'session', 'global');",
        )
        .unwrap();
        conn
    }

    /// Whether any row of the table's segment and index shadow tables holds `token`
    fn in_shadows(conn: &Connection, table: &str, token: &str) -> bool {
        let mut blobs: Vec<Vec<u8>> = Vec::new();
        for sql in [
            format!("SELECT block FROM {table}_data"),
            format!("SELECT CAST(term AS BLOB) FROM {table}_idx WHERE term IS NOT NULL"),
        ] {
            let mut stmt = conn.prepare(&sql).unwrap();
            blobs.extend(
                stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))
                    .unwrap()
                    .map(Result::unwrap),
            );
        }
        blobs
            .iter()
            .any(|blob| blob.windows(token.len()).any(|w| w == token.as_bytes()))
    }

    #[test]
    fn a_deleted_chunk_leaves_no_token_in_the_fts_shadow_tables() {
        let dir = tempfile::tempdir().unwrap();
        let conn = fresh(&dir.path().join("index.db"));
        conn.execute_batch(
            "INSERT INTO chunks (id, doc_id, ordinal, text) VALUES
                 (1, 1, 0, 'common zzqnoteonlytoken'),
                 (2, 2, 0, 'common zzqsessiononlytoken'),
                 (3, 1, 1, 'common kept'),
                 (4, 2, 1, 'common kept');",
        )
        .unwrap();
        for (table, token) in [
            ("chunks_fts", "zzqnoteonlytoken"),
            ("session_fts", "zzqsessiononlytoken"),
        ] {
            assert!(
                in_shadows(&conn, table, token),
                "{table} never held {token}"
            );
        }

        conn.execute_batch("DELETE FROM chunks WHERE id IN (1, 2)")
            .unwrap();
        for (table, token) in [
            ("chunks_fts", "zzqnoteonlytoken"),
            ("session_fts", "zzqsessiononlytoken"),
        ] {
            assert!(
                !in_shadows(&conn, table, token),
                "{table} still holds {token}"
            );
        }
        for table in ["chunks_fts", "chunks_tri", "session_fts"] {
            let on: i64 = conn
                .query_row(
                    &format!("SELECT v FROM {table}_config WHERE k = 'secure-delete'"),
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(on, 1, "{table}");
        }
    }

    fn segments(conn: &Connection, table: &str) -> i64 {
        conn.query_row(
            &format!("SELECT count(DISTINCT segid) FROM {table}_idx"),
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn drain(tidy: &mut Tidy, index: &Connection, personal: &Connection) {
        tidy.next = Instant::now();
        let closing = AtomicBool::new(false);
        let deadline = Instant::now() + NO_WAIT;
        while tidy.wait().is_some() {
            assert!(Instant::now() < deadline, "the merge never ended");
            thread::sleep(tidy.wait().unwrap_or_default());
            tidy.poll(index, personal, &closing);
        }
    }

    /// The rows of `{table}_data` as (id, block)
    fn blocks(conn: &Connection, table: &str) -> HashMap<i64, Vec<u8>> {
        let mut stmt = conn
            .prepare(&format!("SELECT id, block FROM {table}_data"))
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn a_drain_merge_leaves_a_one_segment_table_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (index, personal) = (dir.path().join("index.db"), dir.path().join("personal.db"));
        let conn = fresh(&index);
        let other = fresh(&personal);
        let mut insert = conn
            .prepare("INSERT INTO chunks (id, doc_id, ordinal, text) VALUES (?1, 2, ?1, ?2)")
            .unwrap();
        conn.execute_batch("BEGIN").unwrap();
        for id in 1..=3000 {
            insert
                .execute(rusqlite::params![
                    id,
                    format!("common tok{id} word{}", id * 7)
                ])
                .unwrap();
        }
        conn.execute_batch("COMMIT").unwrap();
        drop(insert);

        let mut tidy = Tidy::new(Arc::new(Jobs::default()));
        tidy.arm_all(&conn, &other);
        drain(&mut tidy, &conn, &other);
        assert_eq!(segments(&conn, "session_fts"), 1);
        let before = blocks(&conn, "session_fts");
        let total: usize = before.values().map(Vec::len).sum();

        conn.execute(
            "INSERT INTO chunks (id, doc_id, ordinal, text) VALUES (9000, 2, 9000, 'common onemore')",
            [],
        )
        .unwrap();
        tidy.arm(&conn, &other);
        drain(&mut tidy, &conn, &other);

        let written: usize = blocks(&conn, "session_fts")
            .iter()
            .filter(|(id, block)| before.get(id) != Some(block))
            .map(|(_, block)| block.len())
            .sum();
        assert!(
            written * 20 < total,
            "the drain merge wrote {written} of {total} bytes"
        );
        assert_eq!(segments(&conn, "session_fts"), 2);

        // The full merge still folds the new segment in
        tidy.arm_all(&conn, &other);
        drain(&mut tidy, &conn, &other);
        assert_eq!(segments(&conn, "session_fts"), 1);
    }

    #[test]
    fn a_drained_backlog_merges_each_table_and_empties_the_wal() {
        let dir = tempfile::tempdir().unwrap();
        let (index, personal) = (dir.path().join("index.db"), dir.path().join("personal.db"));
        let conn = fresh(&index);
        let other = fresh(&personal);
        // One commit per chunk leaves one segment each, until automerge reaches its level
        for id in 1..=30 {
            conn.execute(
                "INSERT INTO chunks (id, doc_id, ordinal, text) VALUES (?1, ?2, ?1, ?3)",
                rusqlite::params![id, 2 - id % 2, format!("common tok{id}")],
            )
            .unwrap();
        }
        for table in ["chunks_fts", "chunks_tri", "session_fts"] {
            assert!(segments(&conn, table) > 1, "{table}");
        }

        let mut tidy = Tidy::new(Arc::new(Jobs::default()));
        tidy.arm(&conn, &other);
        assert!(tidy.wait().is_some_and(|wait| wait > QUIET / 2));
        tidy.arm_all(&conn, &other);
        drain(&mut tidy, &conn, &other);
        for table in ["chunks_fts", "chunks_tri", "session_fts"] {
            assert_eq!(segments(&conn, table), 1, "{table}");
        }
        let wal = fs::metadata(dir.path().join("index.db-wal")).unwrap();
        assert_eq!(wal.len(), 0);
    }
}
