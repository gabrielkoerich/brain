mod edit;
mod entries;
mod files;
#[cfg(test)]
mod hand_edits;
mod handoff;
mod keys;
mod mark;
mod remember;
mod review;
#[cfg(test)]
mod tests;

use std::fmt::{Display, Formatter};
use std::path::PathBuf;
use std::{error, fmt};

use anyhow::Result;
use serde::{Deserialize, Serialize};

pub(crate) use self::edit::memory_note;
use self::edit::{edit_in, forget_in, memory_in};
use self::entries::{approve_in, entries_in};
#[cfg(test)]
pub(crate) use self::files::{CRASH_AFTER_RENAME, CRASH_BEFORE_RENAME};
pub(crate) use self::files::{
    NewRow, NoteText, body_of, caught_up, caught_up_doc, commit_files, doc_id, ensure_trailing_nl,
    ensure_writable, file_of, insert_doc, join_doc, log_event, log_ledger, may_write, parse_doc_id,
    render_note, replace_body, restore, rewrite, sha256_hex, vault_source, write_files, yaml_quote,
};
use self::handoff::handoff_in;
pub(crate) use self::handoff::{nothing_written, summary_handoff};
pub use self::keys::{Claimed, Key, LOST, Pending, Replayed, once};
pub(crate) use self::mark::restamp;
pub use self::remember::remember;
use self::review::review_in;
pub(crate) use self::review::{NEXT, WORRIES, answer, quoted};
pub use self::review::{Review, ReviewChanged};
use crate::store::acl::Access;
use crate::store::db::{Apply, ApplyCx, ApplyOut, Writer, Written};
use crate::text::entries::Candidate;

/// The note changed since it was read
#[derive(Debug)]
pub struct Conflict {
    pub rev: i64,
}

impl Display for Conflict {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "conflict at rev {}", self.rev)
    }
}

impl error::Error for Conflict {}

/// The write is not allowed on this note
#[derive(Debug)]
pub struct WriteDeny(pub &'static str);

impl Display for WriteDeny {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl error::Error for WriteDeny {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Remember {
    /// The file name, made from the title or the first words when it is empty
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
    pub body: String,
    #[serde(rename = "type", default)]
    pub doc_type: Option<String>,
    pub scope: String,
    #[serde(default)]
    pub project: Option<String>,
    /// With `doc_type: learning`, append the body to this topic's `entries.md`
    #[serde(default)]
    pub topic: Option<String>,
    pub agent: String,
    pub session: String,
    pub idempotency_key: String,
    #[serde(default)]
    pub propose_always: bool,
    #[serde(default)]
    pub always: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Edit {
    pub id: String,
    pub rev: i64,
    #[serde(default)]
    pub section: Option<String>,
    pub body: String,
    #[serde(default)]
    pub force: bool,
    pub agent: String,
    pub session: String,
    pub idempotency_key: String,
    /// Sent from a client's spool, so a stale rev parks the body in the inbox instead of failing
    #[serde(default)]
    pub spooled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Forget {
    pub id: String,
    pub rev: i64,
    pub reason: String,
    pub agent: String,
    pub session: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Handoff {
    pub project: String,
    pub body: String,
    pub agent: String,
    pub session: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Approve {
    pub id: String,
    pub agent: String,
    pub session: String,
    #[serde(default)]
    pub idempotency_key: String,
}

/// One Claude memory file as `brain save` read it, which lands as the note `brain import claude-memory` writes
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryFile {
    /// The repo the project folder maps to, which the client works out from its own disk
    pub project: String,
    /// The encoded project folder under `~/.claude/projects`
    pub dir: String,
    pub name: String,
    pub text: String,
    /// The note's rev when this file last landed. None when the client does not know it
    #[serde(default)]
    pub rev: Option<i64>,
    pub idempotency_key: String,
}

/// Learnings for one topic's append-only `entries.md`
#[derive(Debug, Clone)]
pub struct AppendEntries {
    pub scope: String,
    pub project: Option<String>,
    pub topic: String,
    pub candidates: Vec<Candidate>,
    pub agent: String,
    pub session: String,
    pub idempotency_key: String,
}

struct EditJob {
    req: Edit,
    access: Access,
}

struct ForgetJob {
    req: Forget,
    access: Access,
}

struct HandoffJob {
    req: Handoff,
    access: Access,
    by: HandoffBy,
}

enum HandoffBy {
    Agent,
    /// The distiller wrote it, from a session that started at this time when it is known
    Distiller {
        started: Option<String>,
    },
    /// Taken from a compaction summary of the session `source`, true up to `at` in seconds since the epoch
    Summary {
        at: u64,
        source: String,
    },
}

struct ReviewJob {
    req: Review,
    access: Access,
}

struct ApproveJob {
    req: Approve,
    access: Access,
}

struct Active {
    id: i64,
    path: String,
    rev: i64,
    name: String,
    always: bool,
}

pub(crate) struct Planned {
    pub(crate) path: PathBuf,
    /// None deletes the file
    pub(crate) bytes: Option<Vec<u8>>,
}

pub(crate) struct Saved {
    path: PathBuf,
    prev: Option<Vec<u8>>,
}

pub fn edit(writer: &Writer, access: &Access, req: Edit) -> Result<Written> {
    writer.apply(Box::new(EditJob {
        req,
        access: access.clone(),
    }))
}

pub fn forget(writer: &Writer, access: &Access, req: Forget) -> Result<Written> {
    writer.apply(Box::new(ForgetJob {
        req,
        access: access.clone(),
    }))
}

pub fn handoff(writer: &Writer, access: &Access, req: Handoff) -> Result<Written> {
    writer.apply(Box::new(HandoffJob {
        req,
        access: access.clone(),
        by: HandoffBy::Agent,
    }))
}

/// Writes the session's review, or replaces the one the same session wrote before
pub fn review(writer: &Writer, access: &Access, req: Review) -> Result<Written> {
    writer.apply(Box::new(ReviewJob {
        req,
        access: access.clone(),
    }))
}

/**
 * The handoff the distiller takes from a session. An agent's own handoff wins: one from the same
 * session, or one written since `started`, stays, and the answer is that note with status `kept`
 **/
pub fn distilled_handoff(
    writer: &Writer,
    access: &Access,
    req: Handoff,
    started: Option<String>,
) -> Result<Written> {
    writer.apply(Box::new(HandoffJob {
        req,
        access: access.clone(),
        by: HandoffBy::Distiller { started },
    }))
}

pub fn approve(writer: &Writer, access: &Access, req: Approve) -> Result<Written> {
    writer.apply(Box::new(ApproveJob {
        req,
        access: access.clone(),
    }))
}

/**
 * Lands one memory file at the note the import gives it, through the writer, with its rev. A note
 * someone else changed since the file last landed is never overwritten: the file waits in the inbox
 **/
pub fn memory(writer: &Writer, access: &Access, req: MemoryFile) -> Result<Written> {
    writer.apply(Box::new(MemoryJob {
        req,
        access: access.clone(),
    }))
}

pub fn append_entries(writer: &Writer, access: &Access, req: AppendEntries) -> Result<Written> {
    writer.apply(Box::new(EntriesJob {
        req,
        access: access.clone(),
    }))
}

struct EntriesJob {
    req: AppendEntries,
    access: Access,
}

struct MemoryJob {
    req: MemoryFile,
    access: Access,
}

impl Apply for MemoryJob {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        finish(memory_in(cx, &self.req, &self.access))
    }
}

impl Apply for EntriesJob {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        finish(entries_in(cx, &self.req, &self.access))
    }
}

impl Apply for EditJob {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        finish(caught_up_doc(cx, (&self.req.id, &self.access), || {
            edit_in(cx, &self.req, &self.access)
        }))
    }
}

impl Apply for ForgetJob {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        finish(caught_up_doc(cx, (&self.req.id, &self.access), || {
            forget_in(cx, &self.req, &self.access)
        }))
    }
}

impl Apply for HandoffJob {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        finish(handoff_in(cx, &self.req, &self.access, &self.by))
    }
}

impl Apply for ReviewJob {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        finish(review_in(cx, &self.req, &self.access))
    }
}

impl Apply for ApproveJob {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        finish(caught_up_doc(cx, (&self.req.id, &self.access), || {
            approve_in(cx, &self.req, &self.access)
        }))
    }
}

pub(crate) fn finish(result: Result<ApplyOut>) -> ApplyOut {
    match result {
        Ok(out) => out,
        Err(err) => ApplyOut {
            result: Err(err),
            embeds: Vec::new(),
            changed: false,
        },
    }
}

#[derive(Clone)]
struct Row {
    id: i64,
    path: String,
    rev: i64,
    scope: String,
    project: Option<String>,
    status: String,
    created: Option<String>,
    always: bool,
}
