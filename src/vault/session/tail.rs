//! The session archive's one write: grow a session file and index its new tail in one writer job

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::PushConflict;
use super::receive::check;
use crate::config::Source;
use crate::store::acl::{Access, AclDeny};
use crate::store::db::{self, Written};
use crate::store::index::{Grew, Tail, index_tail};
use crate::store::sqlite::Db;
use crate::text::marks::{MARK_CLOSE, MARK_OPEN, summary_ranges};
use crate::vault::compaction;

/**
 * Grows a session archive and indexes the new tail in one writer job. With `append` the job first
 * checks the file still ends where the collector last left it and that the caller may write the
 * session with and without the new text, then appends and fsyncs. The recorded end is only the last
 * bytes, so another session can have it too. Without `append` the job only indexes what a file
 * watcher saw past `from`
 **/
pub struct TailJob {
    pub source: Source,
    pub file: PathBuf,
    pub from: u64,
    pub append: Option<(Tail, String, Access)>,
    /// Write the project's handoff when the indexed tail holds a compaction summary, which only a
    /// watcher pass and a session append ask for
    pub handoff: bool,
}

impl TailJob {
    /// Whether the part this job indexes holds a compaction summary heading
    fn summarizes(&self) -> bool {
        match &self.append {
            Some((_, text, _)) => !summary_ranges(text).is_empty(),
            None => tail_summarizes(&self.file, self.from),
        }
    }

    fn run(&self, cx: &db::ApplyCx<'_>) -> Result<Vec<(Db, i64)>> {
        let config = cx.config.context("writer has no config")?;
        let from = match &self.append {
            Some((prev, text, access)) => {
                let mut handle = fs::OpenOptions::new()
                    .read(true)
                    .append(true)
                    .open(&self.file)
                    .map_err(|_| PushConflict)?;
                if prev.check(&mut handle)? != Some(Grew::Same) {
                    return Err(PushConflict.into());
                }
                if !access.is_owner() {
                    let mut old = String::new();
                    handle.rewind()?;
                    handle.read_to_string(&mut old).map_err(|_| AclDeny)?;
                    check(config, access, &self.file, &old)?;
                    old.push_str(text);
                    check(config, access, &self.file, &old)?;
                }
                if text.is_empty() {
                    return Ok(Vec::new());
                }
                handle
                    .write_all(text.as_bytes())
                    .with_context(|| format!("append {}", self.file.display()))?;
                handle.sync_all()?;
                prev.len
            }
            None => self.from,
        };
        let index = cx.index.unchecked_transaction()?;
        let personal = cx.personal.unchecked_transaction()?;
        match index_tail(&index, &personal, config, &self.source, &self.file, from) {
            Ok(embeds) => {
                personal.commit()?;
                index.commit()?;
                Ok(embeds)
            }
            // The file is written, so the next pass over it brings the index up to date
            Err(err) if self.append.is_some() => {
                eprintln!("index {}: {err:#}", self.file.display());
                Ok(Vec::new())
            }
            Err(err) => Err(err),
        }
    }
}

impl db::Apply for TailJob {
    fn apply(self: Box<Self>, cx: &db::ApplyCx<'_>) -> db::ApplyOut {
        let summarized = self.handoff && self.summarizes();
        let (result, mut embeds) = match self.run(cx) {
            Ok(embeds) => (
                Ok(Written {
                    id: String::new(),
                    path: String::new(),
                    rev: 0,
                    status: String::new(),
                    scope: String::new(),
                    project: None,
                    superseded: Vec::new(),
                }),
                embeds,
            ),
            Err(err) => (Err(err), Vec::new()),
        };
        let mut changed = false;
        if summarized && result.is_ok() {
            let doc = format!("{}/{}", self.source.name, self.source.rel(&self.file));
            let out = compaction::compacted_on_writer(cx, &doc);
            match out.result {
                Ok(_) => {
                    embeds.extend(out.embeds);
                    changed = out.changed;
                }
                // The session is indexed, so a failed handoff is only logged
                Err(err) => eprintln!("handoff from {doc}: {err:#}"),
            }
        }
        db::ApplyOut {
            result,
            embeds,
            changed,
        }
    }
}

/// The lines a collector ends each append with, the time of its newest record, since appends never rewrite the frontmatter
pub(crate) fn updated_mark(ts: &str) -> String {
    format!("\n{MARK_OPEN}{ts}{MARK_CLOSE}\n")
}

/// Whether a session file holds a compaction summary past `from`, the part a watcher's tail job indexes
fn tail_summarizes(file: &Path, from: u64) -> bool {
    let Ok(mut handle) = fs::File::open(file) else {
        return false;
    };
    let mut bytes = Vec::new();
    if handle.seek(SeekFrom::Start(from)).is_err() || handle.read_to_end(&mut bytes).is_err() {
        return false;
    }
    !summary_ranges(&String::from_utf8_lossy(&bytes)).is_empty()
}
