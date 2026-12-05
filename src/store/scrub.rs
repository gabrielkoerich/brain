//! Clears old claim text from an index in place, in short steps on the writer between commands

use std::collections::VecDeque;
use std::ffi::CString;
use std::fs;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, ErrorCode, OptionalExtension};

use crate::store::jobs::Jobs;
use crate::store::sqlite::Db;
#[cfg(test)]
use crate::store::vector::hold;

/// Claims before migration 013 held note text, which stays in free pages and freeblocks until cleared
pub(crate) const CLAIMS: &str = "claims";
/// Holds the free pages while they are written with zeros, so each step takes new ones
const FILL: &str = "scrub_fill";
/// Free pages one step writes or frees, about 1 MB, so a command waits at most one short commit
const PAGES: i64 = 256;
/// Rows of `idempotency` one copy or clear step moves, so a step stays short on a table of any size
pub(crate) const ROWS: i64 = 300;
/// The copy the scrub builds beside `idempotency`, and the old table once the copy took its name
const NEW: &str = "idempotency_new";
const OLD: &str = "idempotency_old";
/// Temp triggers on the writer's connection that mirror each write into the copy while it fills
const MIRRORS: [&str; 3] = [
    "scrub_mirror_insert",
    "scrub_mirror_update",
    "scrub_mirror_delete",
];
/// The rest between steps, so the scrub never takes all of a small host's disk
const PACE: Duration = if cfg!(test) {
    Duration::from_millis(2)
} else {
    Duration::from_millis(10)
};
/// How often a step that met a held lock or a reader tries again
const POLL: Duration = Duration::from_secs(1);
/// A lock or a reader that holds the scrub up this long fails it where `/health` shows it
pub(crate) const BUSY_FOR: Duration = if cfg!(test) {
    Duration::from_secs(3)
} else {
    Duration::from_secs(30)
};
/// Readers come and go on a busy server, so the last checkpoint waits longer for its frames
pub(crate) const CHECKPOINT_FOR: Duration = if cfg!(test) {
    Duration::from_secs(60)
} else {
    Duration::from_secs(300)
};
const AFTER_FAILURE: Duration = Duration::from_secs(600);

/// Marks a scrub done, on a fresh index or once the old bytes are gone from the file and the WAL
pub(crate) fn mark(conn: &Connection, name: &str) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO scrubs (name, done) VALUES (?1, datetime('now'))",
        [name],
    )?;
    Ok(())
}

fn pending(conn: &Connection, name: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT NOT EXISTS (SELECT 1 FROM scrubs WHERE name = ?1)",
        [name],
        |row| row.get(0),
    )?)
}

#[derive(Clone, Copy)]
enum Step {
    Fill,
    Drain,
    Prepare,
    Copy,
    Swap,
    Clear,
    Checkpoint,
}

enum Outcome {
    More,
    Busy,
    Done,
}

struct Target {
    db: Db,
    path: PathBuf,
    step: Step,
    /// The last rowid of `idempotency` the copy has taken
    cursor: i64,
    /// The disk was checked on the first step of this try
    checked: bool,
    next: Instant,
    busy_since: Option<Instant>,
}

/**
 * Runs on the writer thread, one short commit per turn, so a command waits at most one step. With
 * `secure_delete` on, it takes every free page into one table by writing zeros over it, frees those
 * pages again, copies `idempotency` into a new table a few hundred rows per step while temp
 * triggers mirror each write, swaps the names, and deletes the old table in steps, so every page
 * that held old text is freed and zeroed. It marks the scrub once a PASSIVE checkpoint has copied
 * every WAL frame and a TRUNCATE has emptied the -wal file, both retried each second while readers
 * hold them up, so no old page image stays on disk. Each step commits on its own, so a failure or a stop leaves the scrub pending
 **/
pub(crate) struct Scrub {
    targets: VecDeque<Target>,
    jobs: Arc<Jobs>,
}

impl Scrub {
    pub(crate) fn new(jobs: Arc<Jobs>) -> Self {
        Self {
            targets: VecDeque::new(),
            jobs,
        }
    }

    /// Queues every database whose marker is missing, and wakes one that waits after a failure
    pub(crate) fn start(&mut self, index: &Connection, personal: &Connection) {
        for (db, conn) in [(Db::Index, index), (Db::Personal, personal)] {
            if let Some(target) = self.targets.iter_mut().find(|target| target.db == db) {
                target.next = Instant::now();
                continue;
            }

            match pending(conn, CLAIMS) {
                Ok(false) => continue,
                Ok(true) => {}
                Err(err) => {
                    self.jobs.fail("scrub", &err, None);
                    continue;
                }
            }
            let path = PathBuf::from(conn.path().unwrap_or_default());
            // An older release copied the index beside it, and a crash left the copy there
            if !path.as_os_str().is_empty() {
                let mut copy = path.clone().into_os_string();
                copy.push(".scrub");
                let _ = fs::remove_file(copy);
            }
            self.targets.push_back(Target {
                db,
                path,
                step: Step::Fill,
                cursor: 0,
                checked: false,
                next: Instant::now(),
                busy_since: None,
            });
        }
    }

    /// How long the writer may sleep before the scrub needs it
    pub(crate) fn wait(&self) -> Option<Duration> {
        let target = self.targets.front()?;
        Some(target.next.saturating_duration_since(Instant::now()))
    }

    pub(crate) fn poll(&mut self, index: &Connection, personal: &Connection, closing: &AtomicBool) {
        let Some(target) = self.targets.front_mut() else {
            return;
        };
        let now = Instant::now();
        if closing.load(Ordering::SeqCst) || now < target.next {
            return;
        }

        // A test pauses the scrub between steps without holding the writer
        #[cfg(test)]
        if hold::paused(&format!("scrub-step:{}", target.path.display())) {
            target.next = now + PACE;
            return;
        }
        let conn = match target.db {
            Db::Index => index,
            Db::Personal => personal,
        };
        let result = run(target, conn);
        match result {
            Ok(Outcome::Done) => {
                self.jobs.ok("scrub");
                self.targets.pop_front();
            }
            Ok(Outcome::More) => {
                self.jobs.running("scrub");
                target.busy_since = None;
                target.next = Instant::now() + PACE;
            }
            Ok(Outcome::Busy) => {
                let since = *target.busy_since.get_or_insert(now);
                let limit = if matches!(target.step, Step::Checkpoint) {
                    CHECKPOINT_FOR
                } else {
                    BUSY_FOR
                };
                if now.duration_since(since) < limit {
                    target.next = now + POLL;
                    return;
                }

                let err = anyhow!("another connection held the scrub up for {limit:?}");
                self.fail(&err);
            }
            Err(err) => self.fail(&err),
        }
    }

    /// Records the failure for `/health` and waits for a later try, the next start or `Command::Scrub`
    fn fail(&mut self, err: &anyhow::Error) {
        let Some(target) = self.targets.front_mut() else {
            return;
        };
        eprintln!("scrub {}: {err:#}", target.path.display());
        self.jobs.fail("scrub", err, Some(&target.path));
        target.busy_since = None;
        target.checked = false;
        target.next = Instant::now() + AFTER_FAILURE;
    }
}

/// Runs one step with no busy wait, so a lock held elsewhere never stalls the writer
fn run(target: &mut Target, conn: &Connection) -> Result<Outcome> {
    conn.busy_timeout(Duration::ZERO)?;
    let result = step(target, conn);
    conn.busy_timeout(Duration::from_secs(5))?;
    match result {
        Err(err) if busy(&err) => Ok(Outcome::Busy),
        other => other,
    }
}

fn busy(err: &anyhow::Error) -> bool {
    err.downcast_ref::<rusqlite::Error>()
        .and_then(rusqlite::Error::sqlite_error_code)
        .is_some_and(|code| {
            matches!(
                code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked | ErrorCode::SchemaChanged
            )
        })
}

fn step(target: &mut Target, conn: &Connection) -> Result<Outcome> {
    if !target.checked {
        room(&target.path, conn)?;
        target.checked = true;
    }
    match target.step {
        Step::Fill => {
            let (free, size): (i64, i64) = conn.query_row(
                "SELECT freelist_count, page_size FROM pragma_freelist_count(), pragma_page_size()",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(&format!("CREATE TABLE IF NOT EXISTS {FILL} (b BLOB)"))?;
            if free == 0 {
                tx.commit()?;
                target.step = Step::Drain;
                return Ok(Outcome::More);
            }

            // An overflow page carries a 4 byte link, so this takes about that many free pages
            tx.execute(
                &format!("INSERT INTO {FILL} (b) VALUES (zeroblob(?1))"),
                [free.min(PAGES) * (size - 4)],
            )?;
            tx.commit()?;
            relieve(conn)?;
            Ok(Outcome::More)
        }
        Step::Drain => {
            let tx = conn.unchecked_transaction()?;
            let freed = tx.execute(
                &format!("DELETE FROM {FILL} WHERE rowid = (SELECT min(rowid) FROM {FILL})"),
                [],
            )?;
            if freed == 0 {
                tx.execute_batch(&format!("DROP TABLE {FILL}"))?;
                target.step = Step::Prepare;
            }
            tx.commit()?;
            relieve(conn)?;
            Ok(Outcome::More)
        }
        Step::Prepare => {
            target.step = prepare(conn).context("prepare the copy of idempotency")?;
            target.cursor = 0;
            Ok(Outcome::More)
        }
        Step::Copy => {
            let done = copy(conn, &mut target.cursor).context("copy idempotency")?;
            #[cfg(test)]
            hooks::stepped(&target.path);
            if done {
                target.step = Step::Swap;
            }
            Ok(Outcome::More)
        }
        Step::Swap => {
            let tx = conn.unchecked_transaction()?;
            drop_mirrors(&tx)?;
            // Index names are global and the rename moves them to the old table, so they are re-made after it
            let indexes = side_indexes(&tx)?;
            tx.execute_batch(&format!(
                "ALTER TABLE main.idempotency RENAME TO {OLD};
                 ALTER TABLE main.{NEW} RENAME TO idempotency;"
            ))?;
            for (name, sql) in &indexes {
                tx.execute_batch(&format!("DROP INDEX main.\"{name}\"; {sql}"))?;
            }
            tx.commit()?;
            target.step = Step::Clear;
            Ok(Outcome::More)
        }
        Step::Clear => {
            // Deleting in steps keeps each commit short, `secure_delete` zeroes every page it frees
            let tx = conn.unchecked_transaction()?;
            let deleted = tx.execute(
                &format!(
                    "DELETE FROM main.{OLD} WHERE rowid IN
                     (SELECT rowid FROM main.{OLD} ORDER BY rowid LIMIT ?1)"
                ),
                [ROWS],
            )?;
            if deleted == 0 {
                tx.execute_batch(&format!("DROP TABLE main.{OLD}"))?;
                target.step = Step::Checkpoint;
            }
            tx.commit()?;
            #[cfg(test)]
            hooks::stepped(&target.path);
            relieve(conn)?;
            Ok(Outcome::More)
        }
        Step::Checkpoint => {
            // PASSIVE copies frames past readers, TRUNCATE then drops the old bytes from the -wal file
            let (busy, log, copied): (i64, i64, i64) =
                conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
            if busy != 0 || copied < log {
                return Ok(Outcome::Busy);
            }

            let held: i64 =
                conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
            if held != 0 {
                return Ok(Outcome::Busy);
            }

            mark(conn, CLAIMS)?;
            Ok(Outcome::Done)
        }
    }
}

/// Moves what the WAL holds into the file where no reader holds it back, so the WAL stays small
fn relieve(conn: &Connection) -> Result<()> {
    conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))?;
    Ok(())
}

/**
 * A fill step takes free pages and so never grows the file, and a PASSIVE checkpoint follows each
 * step, so the disk needs one step written twice beside the WAL as it stands. The copy can still
 * grow the file by the size of `idempotency`, and a full disk then fails a step, which is retried
 **/
fn room(path: &Path, conn: &Connection) -> Result<()> {
    let size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let wal = fs::metadata(&wal).map_or(0, |meta| meta.len());
    let need = u64::try_from(2 * PAGES * size)
        .unwrap_or(0)
        .saturating_add(wal);
    // A host where statvfs fails still scrubs, and a full disk then fails a step
    let Some(have) = free_bytes(path) else {
        return Ok(());
    };
    if have < need {
        bail!("scrub needs {need} bytes free beside the index, {have} are");
    }

    Ok(())
}

fn free_bytes(path: &Path) -> Option<u64> {
    #[cfg(test)]
    if let Some(bytes) = hooks::free_override(path) {
        return Some(bytes);
    }
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    free_in(dir)
}

/// The bytes an unprivileged process may still write on the filesystem that holds `dir`
pub(crate) fn free_in(dir: &Path) -> Option<u64> {
    let dir = CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut stat = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `dir` is a NUL-terminated path and `stat` is a buffer of the struct statvfs fills
    if unsafe { libc::statvfs(dir.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }

    // SAFETY: statvfs returned 0, so it filled the whole struct
    let stat = unsafe { stat.assume_init() };
    Some(widen(stat.f_bavail).saturating_mul(widen(stat.f_frsize)))
}

// fsblkcnt_t is u32 on macOS and u64 on Linux, so a plain `u64::from` is a useless conversion on Linux
fn widen<T: Into<u64>>(value: T) -> u64 {
    value.into()
}

fn columns(conn: &Connection, table: &str) -> Result<Vec<String>> {
    let names = conn
        .prepare("SELECT name FROM pragma_table_info(?1)")?
        .query_map([table], |row| row.get::<_, String>(0))?
        .map(|name| name.map(|name| format!("\"{}\"", name.replace('"', "\"\""))))
        .collect::<rusqlite::Result<_>>()?;
    Ok(names)
}

fn drop_mirrors(conn: &Connection) -> Result<()> {
    for name in MIRRORS {
        conn.execute_batch(&format!("DROP TRIGGER IF EXISTS temp.{name}"))?;
    }
    Ok(())
}

/**
 * Creates an empty `idempotency_new` with the schema of `idempotency` and the temp triggers that
 * mirror each write into it, so the copy never misses one. A copy a stop cut short is dropped,
 * since its triggers died with the connection. A stop after the swap goes on clearing the old table
 **/
fn prepare(conn: &Connection) -> Result<Step> {
    let tx = conn.unchecked_transaction()?;
    let exists = |table: &str| -> rusqlite::Result<bool> {
        tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |row| row.get(0),
        )
    };
    if exists(OLD)? {
        return Ok(Step::Clear);
    }

    drop_mirrors(&tx)?;
    tx.execute_batch(&format!("DROP TABLE IF EXISTS main.{NEW}"))?;
    let sql: Option<String> = tx
        .query_row(
            "SELECT sql FROM main.sqlite_master WHERE type = 'table' AND name = 'idempotency'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(sql) = sql else {
        tx.commit()?;
        return Ok(Step::Checkpoint);
    };

    let body = sql
        .find('(')
        .map(|at| &sql[at..])
        .context("idempotency has no column list")?;
    tx.execute_batch(&format!("CREATE TABLE main.{NEW} {body}"))?;
    let names = columns(&tx, "idempotency")?;
    let list = names.join(", ");
    let fresh = names
        .iter()
        .map(|name| format!("NEW.{name}"))
        .collect::<Vec<_>>()
        .join(", ");
    let [insert, update, delete] = MIRRORS;
    tx.execute_batch(&format!(
        "CREATE TEMP TRIGGER {insert} AFTER INSERT ON main.idempotency BEGIN
           INSERT OR REPLACE INTO {NEW} (rowid, {list}) VALUES (NEW.rowid, {fresh});
         END;
         CREATE TEMP TRIGGER {update} AFTER UPDATE ON main.idempotency BEGIN
           DELETE FROM {NEW} WHERE rowid = OLD.rowid;
           INSERT OR REPLACE INTO {NEW} (rowid, {list}) VALUES (NEW.rowid, {fresh});
         END;
         CREATE TEMP TRIGGER {delete} AFTER DELETE ON main.idempotency BEGIN
           DELETE FROM {NEW} WHERE rowid = OLD.rowid;
         END;"
    ))?;
    tx.commit()?;
    Ok(Step::Copy)
}

/// The name and `CREATE INDEX` SQL of every index on `idempotency` that is not the primary key's
fn side_indexes(conn: &Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT name, sql FROM main.sqlite_master
         WHERE type = 'index' AND tbl_name = 'idempotency' AND sql IS NOT NULL",
    )?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Copies the next `ROWS` rows of `idempotency` with their rowids, true when none is left past the cursor
fn copy(conn: &Connection, cursor: &mut i64) -> Result<bool> {
    let tx = conn.unchecked_transaction()?;
    let top: Option<i64> = tx.query_row(
        "SELECT max(rowid) FROM (SELECT rowid FROM main.idempotency WHERE rowid > ?1 ORDER BY rowid LIMIT ?2)",
        [*cursor, ROWS],
        |row| row.get(0),
    )?;
    let Some(top) = top else {
        return Ok(true);
    };

    let list = columns(&tx, "idempotency")?.join(", ");
    // The triggers may have taken a row already, so the copy replaces it with the same values
    tx.execute(
        &format!(
            "INSERT OR REPLACE INTO main.{NEW} (rowid, {list}) SELECT rowid, {list}
             FROM main.idempotency WHERE rowid > ?1 AND rowid <= ?2"
        ),
        [*cursor, top],
    )?;
    tx.commit()?;
    *cursor = top;
    Ok(false)
}

#[cfg(test)]
pub(crate) mod hooks {
    use std::sync::{Mutex, PoisonError};

    use super::*;
    use crate::testing;

    static FREE: Mutex<Vec<(PathBuf, u64)>> = Mutex::new(Vec::new());

    /// Makes `free_bytes` answer `bytes` for the database at `path`, or the disk again with `None`
    pub(crate) fn set_free(path: &Path, bytes: Option<u64>) {
        let mut free = FREE.lock().unwrap_or_else(PoisonError::into_inner);
        let path = testing::real(path);
        free.retain(|(file, _)| *file != path);
        if let Some(bytes) = bytes {
            free.push((path, bytes));
        }
    }

    static STEPS: Mutex<Vec<(PathBuf, usize)>> = Mutex::new(Vec::new());

    pub(super) fn stepped(path: &Path) {
        let mut steps = STEPS.lock().unwrap_or_else(PoisonError::into_inner);
        match steps.iter_mut().find(|(file, _)| file == path) {
            Some((_, count)) => *count += 1,
            None => steps.push((path.to_path_buf(), 1)),
        }
    }

    /// How many copy and clear steps the scrub of the database at `path` has finished, busy retries not counted
    pub(crate) fn steps(path: &Path) -> usize {
        let steps = STEPS.lock().unwrap_or_else(PoisonError::into_inner);
        let path = testing::real(path);
        steps
            .iter()
            .find(|(file, _)| *file == path)
            .map_or(0, |(_, count)| *count)
    }

    pub(super) fn free_override(path: &Path) -> Option<u64> {
        let free = FREE.lock().unwrap_or_else(PoisonError::into_inner);
        free.iter()
            .find(|(file, _)| file == path)
            .map(|(_, bytes)| *bytes)
    }
}
