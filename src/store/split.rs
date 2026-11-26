//! Moves session chunks out of `chunks_fts` into `session_fts`, in short steps on the writer between commands

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use rusqlite::{Connection, ErrorCode};

use crate::store::jobs::Jobs;
use crate::store::sqlite::Db;
#[cfg(test)]
use crate::store::vector::hold;

/// Chunk ids one fill step copies, so a command waits at most one short commit
const ROWS: i64 = 500;
/// Rows of the old table's shadow tables one clear step deletes
const CLEAR: i64 = 256;
/// The old `chunks_fts` after the swap, until the clear steps empty and drop it
const OLD: &str = "chunks_fts_old";
const PACE: Duration = Duration::from_millis(10);
const POLL: Duration = Duration::from_secs(1);
const BUSY_FOR: Duration = Duration::from_secs(30);
const AFTER_FAILURE: Duration = Duration::from_secs(600);

/// The triggers once the split is done. Notes go to `chunks_fts` and `chunks_tri`, sessions to `session_fts`
const SWAP: &str = "
DROP TRIGGER chunks_ai;
DROP TRIGGER chunks_ad;
DROP TRIGGER chunks_au;
DROP TRIGGER split_ai;
DROP TRIGGER split_ad;
DROP TRIGGER split_au;
DROP TABLE fts_split;
ALTER TABLE chunks_fts RENAME TO chunks_fts_old;
ALTER TABLE notes_fts RENAME TO chunks_fts;

CREATE TRIGGER chunks_ai AFTER INSERT ON chunks BEGIN
    INSERT INTO chunks_fts (rowid, text)
        SELECT new.id, new.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path NOT LIKE 'sessions/%';
    INSERT INTO chunks_tri (rowid, text)
        SELECT new.id, new.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path NOT LIKE 'sessions/%';
    INSERT INTO session_fts (rowid, text)
        SELECT new.id, new.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path LIKE 'sessions/%';
END;

CREATE TRIGGER chunks_ad AFTER DELETE ON chunks BEGIN
    INSERT INTO chunks_fts (chunks_fts, rowid, text)
        SELECT 'delete', old.id, old.text
        WHERE NOT EXISTS (
            SELECT 1 FROM docs WHERE docs.id = old.doc_id AND docs.path LIKE 'sessions/%'
        );
    INSERT INTO chunks_tri (chunks_tri, rowid, text)
        SELECT 'delete', old.id, old.text
        WHERE NOT EXISTS (
            SELECT 1 FROM docs WHERE docs.id = old.doc_id AND docs.path LIKE 'sessions/%'
        );
    INSERT INTO session_fts (session_fts, rowid, text)
        SELECT 'delete', old.id, old.text FROM docs
        WHERE docs.id = old.doc_id AND docs.path LIKE 'sessions/%';
END;

CREATE TRIGGER chunks_au AFTER UPDATE OF text ON chunks BEGIN
    INSERT INTO chunks_fts (chunks_fts, rowid, text)
        SELECT 'delete', old.id, old.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path NOT LIKE 'sessions/%';
    INSERT INTO chunks_fts (rowid, text)
        SELECT new.id, new.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path NOT LIKE 'sessions/%';
    INSERT INTO chunks_tri (chunks_tri, rowid, text)
        SELECT 'delete', old.id, old.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path NOT LIKE 'sessions/%';
    INSERT INTO chunks_tri (rowid, text)
        SELECT new.id, new.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path NOT LIKE 'sessions/%';
    INSERT INTO session_fts (session_fts, rowid, text)
        SELECT 'delete', old.id, old.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path LIKE 'sessions/%';
    INSERT INTO session_fts (rowid, text)
        SELECT new.id, new.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path LIKE 'sessions/%';
END;
";

enum Step {
    Fill(i64),
    Swap,
    Clear,
}

enum Outcome {
    More,
    Done,
}

fn exists(conn: &Connection, table: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [table],
        |row| row.get(0),
    )?)
}

/// True until the swap, while `chunks_fts` still holds the session chunks and `session_fts` is partial
pub(crate) fn building(conn: &Connection) -> Result<bool> {
    exists(conn, "fts_split")
}

fn next_step(conn: &Connection) -> Result<Option<Step>> {
    if building(conn)? {
        let cursor: i64 = conn.query_row("SELECT cursor FROM fts_split", [], |row| row.get(0))?;
        let top: i64 = conn.query_row("SELECT coalesce(max(id), 0) FROM chunks", [], |row| {
            row.get(0)
        })?;
        return Ok(Some(if cursor >= top {
            Step::Swap
        } else {
            Step::Fill(cursor)
        }));
    }

    if exists(conn, OLD)? {
        return Ok(Some(Step::Clear));
    }

    Ok(None)
}

fn step(conn: &Connection) -> Result<Outcome> {
    let Some(next) = next_step(conn)? else {
        return Ok(Outcome::Done);
    };
    let tx = conn.unchecked_transaction()?;
    match next {
        Step::Fill(cursor) => {
            let to = cursor + ROWS;
            for (table, test) in [("notes_fts", "NOT LIKE"), ("session_fts", "LIKE")] {
                tx.execute(
                    &format!(
                        "INSERT INTO {table} (rowid, text)
                         SELECT c.id, c.text FROM chunks c JOIN docs d ON d.id = c.doc_id
                         WHERE c.id > ?1 AND c.id <= ?2 AND d.path {test} 'sessions/%'"
                    ),
                    [cursor, to],
                )?;
            }
            tx.execute("UPDATE fts_split SET cursor = ?1", [to])?;
        }
        Step::Swap => tx.execute_batch(SWAP)?,
        Step::Clear => {
            // Deleting in steps keeps each commit short, `secure_delete` zeroes every page it frees
            let mut deleted = 0;
            for shadow in ["data", "docsize"] {
                deleted += tx.execute(
                    &format!(
                        "DELETE FROM {OLD}_{shadow} WHERE rowid IN
                         (SELECT rowid FROM {OLD}_{shadow} LIMIT ?1)"
                    ),
                    [CLEAR],
                )?;
            }
            if deleted == 0 {
                tx.execute_batch(&format!("DROP TABLE {OLD}"))?;
            }
        }
    }
    tx.commit()?;
    conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))?;
    Ok(Outcome::More)
}

/// Runs every step at once on an index whose fill is one step, so its open leaves it whole
pub(crate) fn finish_small(conn: &Connection) -> Result<()> {
    let top: i64 = conn.query_row("SELECT coalesce(max(id), 0) FROM chunks", [], |row| {
        row.get(0)
    })?;
    if top <= ROWS {
        while let Outcome::More = step(conn)? {}
    }

    Ok(())
}

fn busy(err: &anyhow::Error) -> bool {
    err.downcast_ref::<rusqlite::Error>()
        .and_then(rusqlite::Error::sqlite_error_code)
        .is_some_and(|code| matches!(code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked))
}

/**
 * Runs on the writer thread, one short commit per turn. It copies the chunks into `notes_fts` and
 * `session_fts` by id ranges while triggers keep the copied ranges current, then in one commit
 * renames `notes_fts` to `chunks_fts` and puts in the triggers that route by path. The old table
 * is emptied in steps and dropped. Each step commits on its own, so a stop resumes where it was
 **/
pub(crate) struct Split {
    pending: Vec<Db>,
    next: Instant,
    busy_since: Option<Instant>,
    jobs: Arc<Jobs>,
}

impl Split {
    pub(crate) fn new(jobs: Arc<Jobs>, index: &Connection, personal: &Connection) -> Self {
        let mut pending = Vec::new();
        for (db, conn) in [(Db::Index, index), (Db::Personal, personal)] {
            match next_step(conn) {
                Ok(None) => {}
                Ok(Some(_)) => pending.push(db),
                Err(err) => jobs.fail("split", &err, None),
            }
        }
        Self {
            pending,
            next: Instant::now(),
            busy_since: None,
            jobs,
        }
    }

    /// How long the writer may sleep before the split needs it
    pub(crate) fn wait(&self) -> Option<Duration> {
        self.pending.first()?;
        Some(self.next.saturating_duration_since(Instant::now()))
    }

    pub(crate) fn poll(&mut self, index: &Connection, personal: &Connection, closing: &AtomicBool) {
        let Some(db) = self.pending.first().copied() else {
            return;
        };
        let now = Instant::now();
        if closing.load(Ordering::SeqCst) || now < self.next {
            return;
        }

        #[cfg(test)]
        if hold::paused("split-step") {
            self.next = now + PACE;
            return;
        }
        let conn = match db {
            Db::Index => index,
            Db::Personal => personal,
        };
        // No busy wait, so a lock held elsewhere never stalls the writer
        let result = conn
            .busy_timeout(Duration::ZERO)
            .map_err(anyhow::Error::from)
            .and_then(|()| step(conn));
        if let Err(err) = conn.busy_timeout(Duration::from_secs(5)) {
            self.fail(&err.into());
            return;
        }
        match result {
            Ok(Outcome::Done) => {
                self.pending.remove(0);
                self.busy_since = None;
                self.next = now;
                if self.pending.is_empty() {
                    self.jobs.ok("split");
                }
            }
            Ok(Outcome::More) => {
                self.jobs.running("split");
                self.busy_since = None;
                self.next = Instant::now() + PACE;
            }
            Err(err) if busy(&err) => {
                let since = *self.busy_since.get_or_insert(now);
                if now.duration_since(since) < BUSY_FOR {
                    self.next = now + POLL;
                    return;
                }

                self.fail(&anyhow!(
                    "another connection held the split up for {BUSY_FOR:?}"
                ));
            }
            Err(err) => self.fail(&err),
        }
    }

    fn fail(&mut self, err: &anyhow::Error) {
        eprintln!("split fts: {err:#}");
        self.jobs.fail("split", err, None);
        self.busy_since = None;
        self.next = Instant::now() + AFTER_FAILURE;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;
    use std::thread;

    use super::*;
    use crate::store::db::Writer;
    use crate::store::sqlite::MIGRATIONS;
    use crate::testing::NO_WAIT;
    use crate::{
        clock,
        store::{db, sqlite},
    };

    /// An index at schema 14 with `n` chunks that alternate between a note and a session
    fn old_index(path: &Path, n: i64) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch("PRAGMA journal_mode = WAL").unwrap();
        for sql in &MIGRATIONS[..14] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", 14).unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        tx.execute_batch(
            "INSERT INTO docs (id, path, hash, type, scope) VALUES
                 (1, 'vault/n.md', 'h', 'note', 'global'),
                 (2, 'sessions/claude/s.md', 'h', 'session', 'global');",
        )
        .unwrap();
        for id in 1..=n {
            tx.execute(
                "INSERT INTO chunks (id, doc_id, ordinal, text) VALUES (?1, ?2, ?1, ?3)",
                rusqlite::params![id, 2 - id % 2, format!("common tok{id}")],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        conn
    }

    fn ids(conn: &Connection, table: &str, word: &str) -> BTreeSet<i64> {
        let mut stmt = conn
            .prepare(&format!("SELECT rowid FROM {table} WHERE {table} MATCH ?1"))
            .unwrap();
        stmt.query_map([word], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// The chunk ids whose doc path passes `test`, `LIKE` for sessions and `NOT LIKE` for notes
    fn chunk_ids(conn: &Connection, test: &str) -> BTreeSet<i64> {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT c.id FROM chunks c JOIN docs d ON d.id = c.doc_id
                 WHERE d.path {test} 'sessions/%'"
            ))
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn whole(conn: &Connection, table: &str) {
        let check = format!("INSERT INTO {table} ({table}) VALUES ('integrity-check')");
        conn.execute(&check, [])
            .unwrap_or_else(|err| panic!("{table}: {err}"));
    }

    #[test]
    fn writes_mid_fill_leave_each_chunk_in_the_table_of_its_doc() {
        let dir = tempfile::tempdir().unwrap();
        let conn = old_index(&dir.path().join("index.db"), 1200);
        db::migrate(&conn).unwrap();
        assert!(
            building(&conn).unwrap(),
            "a large index splits on the writer"
        );
        assert!(matches!(step(&conn).unwrap(), Outcome::More));
        // Chunks on both sides of the cursor, of a note and of a session
        conn.execute_batch(
            "DELETE FROM chunks WHERE id IN (10, 11, 900, 901);
             INSERT INTO chunks (id, doc_id, ordinal, text) VALUES (10, 2, 5000, 'common again');
             UPDATE chunks SET text = 'common changed' WHERE id IN (20, 21, 1000, 1001);
             INSERT INTO chunks (doc_id, ordinal, text) VALUES (1, 6000, 'common new'), (2, 6001, 'common new');",
        )
        .unwrap();
        let all: BTreeSet<i64> = chunk_ids(&conn, "NOT LIKE")
            .union(&chunk_ids(&conn, "LIKE"))
            .copied()
            .collect();
        assert_eq!(ids(&conn, "chunks_fts", "common"), all);
        whole(&conn, "chunks_fts");

        while let Outcome::More = step(&conn).unwrap() {}
        assert!(!building(&conn).unwrap());
        assert!(!exists(&conn, OLD).unwrap());
        assert_eq!(
            ids(&conn, "chunks_fts", "common"),
            chunk_ids(&conn, "NOT LIKE")
        );
        assert_eq!(
            ids(&conn, "session_fts", "common"),
            chunk_ids(&conn, "LIKE")
        );
        for word in ["tok20", "tok21", "tok1000", "tok1001", "tok900", "tok11"] {
            assert!(ids(&conn, "chunks_fts", word).is_empty(), "{word}");
            assert!(ids(&conn, "session_fts", word).is_empty(), "{word}");
        }
        for table in ["chunks_fts", "chunks_tri", "session_fts"] {
            whole(&conn, table);
        }

        // The final triggers route by path too
        conn.execute_batch(
            "INSERT INTO chunks (doc_id, ordinal, text) VALUES (1, 7000, 'common last'), (2, 7001, 'common last');
             DELETE FROM chunks WHERE id IN (30, 31);
             UPDATE chunks SET text = 'common edited' WHERE id IN (40, 41);",
        )
        .unwrap();
        assert_eq!(
            ids(&conn, "chunks_fts", "common"),
            chunk_ids(&conn, "NOT LIKE")
        );
        assert_eq!(
            ids(&conn, "session_fts", "common"),
            chunk_ids(&conn, "LIKE")
        );
        for table in ["chunks_fts", "chunks_tri", "session_fts"] {
            whole(&conn, table);
        }
    }

    #[test]
    fn the_writer_splits_an_older_index_between_commands() {
        let dir = tempfile::tempdir().unwrap();
        let (index, personal) = (dir.path().join("index.db"), dir.path().join("personal.db"));
        drop(old_index(&index, 1200));
        let writer = Writer::spawn(&index, &personal).unwrap();
        let deadline = Instant::now() + NO_WAIT;
        loop {
            let (jobs, _) = writer.jobs().snapshot(clock::now_secs());
            if jobs.get("split").is_some_and(|job| job.last_ok.is_some()) {
                break;
            }
            assert!(Instant::now() < deadline, "the split never ended: {jobs:?}");
            thread::sleep(Duration::from_millis(10));
        }
        let conn = sqlite::open_reader(&index).unwrap();
        assert!(!building(&conn).unwrap());
        assert!(!exists(&conn, OLD).unwrap());
        assert_eq!(ids(&conn, "chunks_fts", "common").len(), 600);
        assert_eq!(ids(&conn, "session_fts", "common").len(), 600);
    }
}
