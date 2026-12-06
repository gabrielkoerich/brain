//! Fills the byte offset of note chunks indexed before chunks stored one, in short steps on the writer

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::{Connection, params};

use crate::config::Config;
use crate::store::jobs::Jobs;
use crate::store::scrub::mark;
use crate::store::sqlite::Db;

/// The `scrubs` row that marks a database whose note chunks were searched for their offsets
pub(crate) const OFFSETS: &str = "offsets";
/// Docs one step reads, so a command waits at most a few dozen file reads and one short commit
const DOCS: i64 = 50;
const PACE: Duration = Duration::from_millis(10);
const AFTER_FAILURE: Duration = Duration::from_secs(600);

/// A chunk of one doc in ordinal order: id, stored offset and text
type Row = (i64, Option<i64>, String);

/**
 * Runs on the writer thread, one step per turn. Each step reads the files of the next notes that
 * hold a chunk with no `byte_start`, finds each such chunk's text in its file and stores where it
 * starts. A chunk whose text is no longer in the file keeps no offset. Only `byte_start` changes,
 * so vectors and FTS rows stay as they are. The cursor lives in memory, and a restart reads again
 * only the notes still missing an offset. The `offsets` row in `scrubs` ends it for good
 **/
pub(crate) struct Offsets {
    /// Each database still to fill, with the last doc id done
    pending: Vec<(Db, i64)>,
    next: Instant,
    jobs: Arc<Jobs>,
}

impl Offsets {
    /**
     * Fills a database with one step of notes at once, so its open leaves it whole, and queues each
     * larger one with no marker. Without a config no file can be read, so none is queued
     **/
    pub(crate) fn new(
        jobs: Arc<Jobs>,
        config: Option<&Config>,
        index: &Connection,
        personal: &Connection,
    ) -> Self {
        let mut pending = Vec::new();
        if let Some(config) = config {
            for (db, conn) in [(Db::Index, index), (Db::Personal, personal)] {
                match finish_small(conn, config) {
                    Ok(true) => {}
                    Ok(false) => pending.push((db, 0)),
                    Err(err) => {
                        jobs.fail(OFFSETS, &err, None);
                        pending.push((db, 0));
                    }
                }
            }
        }
        Self {
            pending,
            next: Instant::now(),
            jobs,
        }
    }

    /// How long the writer may sleep before the fill needs it
    pub(crate) fn wait(&self) -> Option<Duration> {
        self.pending.first()?;
        Some(self.next.saturating_duration_since(Instant::now()))
    }

    pub(crate) fn poll(
        &mut self,
        index: &Connection,
        personal: &Connection,
        config: Option<&Config>,
        closing: &AtomicBool,
    ) {
        let (Some(&(db, after)), Some(config)) = (self.pending.first(), config) else {
            return;
        };
        let now = Instant::now();
        if closing.load(Ordering::SeqCst) || now < self.next {
            return;
        }

        let conn = match db {
            Db::Index => index,
            Db::Personal => personal,
        };
        match step(conn, config, after) {
            Ok(Some(cursor)) => {
                self.jobs.running(OFFSETS);
                self.pending[0].1 = cursor;
                self.next = Instant::now() + PACE;
            }
            Ok(None) => {
                self.pending.remove(0);
                self.next = now;
                if self.pending.is_empty() {
                    self.jobs.ok(OFFSETS);
                }
            }
            Err(err) => {
                eprintln!("fill offsets: {err:#}");
                self.jobs.fail(OFFSETS, &err, None);
                self.next = Instant::now() + AFTER_FAILURE;
            }
        }
    }
}

/// True once the database is filled, at once when its notes fit in one step
fn finish_small(conn: &Connection, config: &Config) -> Result<bool> {
    let (done, left): (bool, i64) = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM scrubs WHERE name = ?1),
                (SELECT count(*) FROM docs d WHERE path NOT LIKE 'sessions/%'
                 AND EXISTS (SELECT 1 FROM chunks WHERE doc_id = d.id AND byte_start IS NULL))",
        [OFFSETS],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if done {
        return Ok(true);
    }

    if left > DOCS {
        return Ok(false);
    }

    let mut cursor = 0;
    while let Some(next) = step(conn, config, cursor)? {
        cursor = next;
    }
    Ok(true)
}

/// Fills the notes after doc `after` and returns the last doc id it read, or `None` once none is left
pub(crate) fn step(conn: &Connection, config: &Config, after: i64) -> Result<Option<i64>> {
    let docs: Vec<(i64, String)> = conn
        .prepare(
            "SELECT id, path FROM docs d WHERE id > ?1 AND path NOT LIKE 'sessions/%'
             AND EXISTS (SELECT 1 FROM chunks WHERE doc_id = d.id AND byte_start IS NULL)
             ORDER BY id LIMIT ?2",
        )?
        .query_map(params![after, DOCS], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let Some(&(last, _)) = docs.last() else {
        mark(conn, OFFSETS)?;
        return Ok(None);
    };
    let mut found = Vec::new();
    let mut stmt =
        conn.prepare("SELECT id, byte_start, text FROM chunks WHERE doc_id = ?1 ORDER BY ordinal")?;
    for (id, path) in &docs {
        let Some(file) = note_text(config, path) else {
            continue;
        };
        let chunks: Vec<Row> = stmt
            .query_map([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<_, _>>()?;
        found.extend(locate(&file, &chunks));
    }
    let tx = conn.unchecked_transaction()?;
    for (id, start) in found {
        tx.execute(
            "UPDATE chunks SET byte_start = ?1 WHERE id = ?2 AND byte_start IS NULL",
            params![start, id],
        )?;
    }
    tx.commit()?;
    Ok(Some(last))
}

/// The text of a note's file, `None` for an unknown source, a missing file or anything but a plain file
fn note_text(config: &Config, path: &str) -> Option<String> {
    let (name, rel) = path.split_once('/')?;
    let file = config.source_named(name)?.path.join(rel);
    // A FIFO or a device would block the writer on its read
    if !fs::metadata(&file).is_ok_and(|meta| meta.is_file()) {
        return None;
    }
    fs::read_to_string(file).ok()
}

/// The offset of each chunk with none, searched from the start of the chunk before it, since chunks follow the file in order
fn locate(file: &str, chunks: &[Row]) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    let mut from = 0;
    for (id, start, text) in chunks {
        if let Some(start) = start {
            from = usize::try_from(*start).unwrap_or(0);
            continue;
        }

        let Some(at) = file
            .get(from..)
            .and_then(|rest| rest.find(text.as_str()))
            .map(|at| from + at)
            .or_else(|| file.find(text.as_str()))
        else {
            continue;
        };
        if let Ok(start) = i64::try_from(at) {
            out.push((*id, start));
            from = at;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chunk_is_found_after_the_one_before_it() {
        let file = "# a\n\nsame\n\n# b\n\nsame\n";
        let chunks = [
            (1, None, "# a\n\nsame".to_string()),
            (2, None, "same".to_string()),
            (3, Some(11), "# b".to_string()),
            (4, None, "same".to_string()),
            (5, None, "gone".to_string()),
        ];
        assert_eq!(locate(file, &chunks), [(1, 0), (2, 5), (4, 16)]);
    }
}
