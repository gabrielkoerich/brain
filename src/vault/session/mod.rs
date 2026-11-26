mod builder;
mod claude;
mod codex;
mod cx;
mod grok;
mod job;
mod opencode;
mod push;
mod receive;
mod render;
mod spool;
mod tail;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::fmt::{Display, Formatter};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;
use std::{error, fmt, fs};

use anyhow::{Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};

pub(crate) use self::builder::{Meta, Outcome};
pub use self::job::{INTERVAL_SECS, LABEL, Launchd, agent_path, install, plist, uninstall};
pub use self::push::{
    flush, flush_writes, push, push_transcript, push_with, remote_distill, send_now, write_through,
};
pub use self::receive::{list_one, list_state, receive};
use self::render::month_of;
pub use self::render::render;
pub(crate) use self::spool::messages;
pub use self::spool::{
    BRAIN_HEADER, Fate, NoConnection, Parked, Rejected, Spool, SpooledWrite, Status as SpoolStatus,
    Through, UNREACHABLE, Unreachable, WriteStats, no_connection, queued_line, saved_line, send,
    send_read, unreachable,
};
pub use self::tail::TailJob;
use crate::config::Config;
use crate::store::db::Writer;
use crate::text::marks::{CLAUDE, CODEX, GROK, OPENCODE};
use crate::vault::import;
use crate::vault::import::{Roots, known_repos};

pub const CHECKPOINT_SOURCE: &str = "sessions";

/// Checkpoint hash for a session with nothing worth archiving, so the next run skips it unread
pub(crate) const SKIPPED_HASH: &str = "ignored";

/// A collector POST the server will not store
#[derive(Debug)]
pub struct BadPush;

impl Display for BadPush {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("bad request")
    }
}

impl error::Error for BadPush {}

/// An append whose `prev_hash` no longer names the end of the stored transcript, so the collector
/// sends the whole session instead
#[derive(Debug)]
pub struct PushConflict;

impl Display for PushConflict {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("the stored transcript does not end where the append starts")
    }
}

impl error::Error for PushConflict {}

/// The server answered with a status other than 200
#[derive(Debug)]
pub struct ServerStatus {
    pub code: u16,
    pub body: String,
}

impl Display for ServerStatus {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "brain server returned {}: {}", self.code, self.body)
    }
}

impl error::Error for ServerStatus {}

/// One checkpoint the collector already pushed, used to skip unread files
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    pub id: String,
    pub hash: String,
    pub mtime: i64,
    pub present: bool,
}

/// One session archive, or an ignore, sent to the server
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Push {
    pub agent: String,
    pub id: String,
    pub hash: String,
    pub mtime: i64,
    #[serde(default)]
    pub ignore: bool,
    pub text: Option<String>,
    pub started: Option<String>,
    #[serde(default)]
    pub rules: Vec<String>,
    /// `text` holds only the turns after the stored transcript, which must end at `prev_hash`
    #[serde(default)]
    pub append: bool,
    #[serde(default)]
    pub prev_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushResult {
    pub written: bool,
    pub ignored: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub sessions: usize,
    pub written: usize,
    pub skipped: usize,
    pub ignored: usize,
    pub unknown: usize,
    pub dropped: usize,
    pub truncated: usize,
    pub redacted: usize,
    pub failed: usize,
    pub spooled: usize,
    pub flushed: usize,
    pub rejected: usize,
}

/// Per-session parse counters, recorded in the written file
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub records: usize,
    pub unknown: usize,
    pub dropped: usize,
    pub truncated: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Turn {
    User(String),
    Assistant(String),
    /// The summary the agent wrote when it compacted the session, true up to `at`
    Summary {
        at: Option<String>,
        text: String,
    },
    Thinking(String),
    Tool {
        name: String,
        input: String,
        output: String,
        error: bool,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Session {
    pub agent: String,
    pub id: String,
    pub title: Option<String>,
    /// Set when the parser knows the repo from where the session was stored, as a fallback for `cwd`
    pub project: Option<String>,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub model: Option<String>,
    /// The id of the session that started this one as a sub-agent, of the same agent
    pub parent: Option<String>,
    pub started: Option<String>,
    pub updated: Option<String>,
    pub turns: Vec<Turn>,
    pub counts: Counts,
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub home: PathBuf,
    pub claude: Option<PathBuf>,
    pub codex: Option<PathBuf>,
    pub opencode: Option<PathBuf>,
    pub grok: Option<PathBuf>,
    /// Stop after this many sessions per agent, which is how the distillation sample is priced
    pub limit: Option<usize>,
}

pub fn default_claude_sessions(home: &Path) -> PathBuf {
    home.join(".claude/projects")
}

pub fn default_codex_sessions(home: &Path) -> PathBuf {
    home.join(".codex/sessions")
}

pub fn default_opencode_db(home: &Path) -> PathBuf {
    home.join(".local/share/opencode/opencode.db")
}

pub fn default_grok_sessions(home: &Path) -> PathBuf {
    home.join(".grok/sessions")
}

pub fn collect(config: &Config, opts: &Options) -> Result<Stats> {
    let writer = Writer::open(config)?;
    collect_with(config, opts, &writer)
}

pub fn collect_with(config: &Config, opts: &Options, writer: &Writer) -> Result<Stats> {
    collect_into(opts, &Local { config, writer }, None)
}

/// The local twin of `push_transcript`, for a machine that runs the index itself
pub fn collect_transcript(
    config: &Config,
    writer: &Writer,
    home: &Path,
    transcript: &Path,
) -> Result<Stats> {
    transcript_into(home, transcript, &Local { config, writer }, None)
}

fn transcript_into(
    home: &Path,
    transcript: &Path,
    sink: &dyn Sink,
    spool: Option<&Spool>,
) -> Result<Stats> {
    let roots = Roots::from_env(home);
    let mut cx = Cx {
        sink,
        spool,
        repos: known_repos(&roots),
        roots,
        limit: None,
        stats: Stats::default(),
    };
    let repo = claude::repo_of(&cx, transcript);
    claude::collect_file(&mut cx, transcript, repo.as_ref())?;
    Ok(cx.stats)
}

fn collect_into(opts: &Options, sink: &dyn Sink, spool: Option<&Spool>) -> Result<Stats> {
    let roots = Roots::from_env(&opts.home);
    let mut cx = Cx {
        sink,
        spool,
        repos: known_repos(&roots),
        roots,
        limit: opts.limit,
        stats: Stats::default(),
    };

    if let Some(dir) = opts.claude.as_deref().filter(|dir| dir.exists()) {
        claude::collect(&mut cx, dir)?;
    }
    if let Some(dir) = opts.codex.as_deref().filter(|dir| dir.exists()) {
        codex::collect(&mut cx, dir)?;
    }
    if let Some(db) = opts.opencode.as_deref().filter(|db| db.is_file()) {
        opencode::collect(&mut cx, db)?;
    }
    if let Some(dir) = opts.grok.as_deref().filter(|dir| dir.exists()) {
        grok::collect(&mut cx, dir)?;
    }
    Ok(cx.stats)
}

trait Sink {
    fn checkpoint(&self, agent: &str, id: &str) -> Result<Option<Seen>>;
    fn push(&self, req: Push) -> Result<PushResult>;
}

struct Local<'a> {
    config: &'a Config,
    writer: &'a Writer,
}

impl Sink for Local<'_> {
    fn checkpoint(&self, agent: &str, id: &str) -> Result<Option<Seen>> {
        let Some(cp) = self
            .writer
            .get_checkpoint(CHECKPOINT_SOURCE, &external_id(agent, id))?
        else {
            return Ok(None);
        };
        Ok(Some(Seen {
            id: external_id(agent, id),
            hash: cp.hash,
            mtime: cp.mtime,
            present: find_in_raw(self.config, agent, id).is_some(),
        }))
    }

    fn push(&self, req: Push) -> Result<PushResult> {
        receive(self.config, self.writer, req)
    }
}

/// What every parser needs to turn one parsed session into a file in `raw/`
pub(crate) struct Cx<'a> {
    sink: &'a dyn Sink,
    spool: Option<&'a Spool>,
    roots: Roots,
    repos: Vec<String>,
    limit: Option<usize>,
    stats: Stats,
}

pub(crate) struct Builder {
    session: Session,
    seen: HashSet<String>,
    calls: HashMap<String, usize>,
    /// Calls with no output yet. A cut here would split a call from its output across two pushes
    pending: HashSet<String>,
}

pub(crate) fn jsonl_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    visit_jsonl(root, &mut out)?;
    out.sort();
    Ok(out)
}

fn visit_jsonl(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries = fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }

        match entry.file_type() {
            Ok(kind) if kind.is_dir() => visit_jsonl(&path, out)?,
            Ok(kind)
                if kind.is_file()
                    && path.extension().and_then(|ext| ext.to_str()) == Some("jsonl") =>
            {
                out.push(path);
            }
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn mtime_secs(path: &Path) -> i64 {
    import::mtime_secs(path).unwrap_or(0)
}

pub(crate) fn hash(bytes: &[u8]) -> String {
    import::sha256_hex(bytes)
}

/// Reads one JSONL record into a builder
pub(crate) type Line = fn(&mut Builder, &str);

/// The JSON text of a value, flattened to what a reader needs: a string stays a string, a list of
/// content blocks becomes their text, and anything else becomes compact JSON
pub(crate) fn flatten(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(items) => items
            .iter()
            .map(flatten)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        serde_json::Value::Object(fields) => fields
            .get("text")
            .or_else(|| fields.get("content"))
            .or_else(|| fields.get("output"))
            .map_or_else(|| value.to_string(), flatten),
        other => other.to_string(),
    }
}

pub(crate) fn external_id(agent: &str, id: &str) -> String {
    format!("{agent}:{id}")
}

/// The month dir comes from the session's own start time, and a reparse can move it, so an existing
/// file is looked up across months rather than at one guessed path
pub(crate) fn find_in_raw(config: &Config, agent: &str, id: &str) -> Option<PathBuf> {
    let months = fs::read_dir(config.raw_dir().join(agent)).ok()?;
    months
        .flatten()
        .map(|month| month.path().join(format!("{id}.md")))
        .find(|candidate| candidate.is_file())
}

pub(crate) fn archive_path(
    config: &Config,
    agent: &str,
    id: &str,
    started: Option<&str>,
) -> PathBuf {
    config
        .raw_dir()
        .join(agent)
        .join(month_of(started))
        .join(format!("{id}.md"))
}

fn valid_agent(agent: &str) -> bool {
    matches!(agent, CLAUDE | CODEX | OPENCODE | GROK)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Maps a working directory to the repo it belongs to, and `None` when it belongs to none. A
/// worktree resolves to its repo, so every session for `webapp` lands under `webapp` whichever
/// checkout it ran in
pub fn repo_for_path(path: &Path, roots: &Roots, repos: &[String]) -> Option<String> {
    // A Claude worktree lives inside the repo, so the repo is whatever its prefix resolves to
    if let Some(prefix) = strip_after(path, ".claude/worktrees") {
        return repo_for_path(&prefix, roots, repos);
    }

    // A worktree root holds `<repo>/<branch>`, so one component under it is a branch and names no repo
    for root in &roots.worktrees {
        if let Some(name) = repo_under(path, &root.path, 2) {
            return Some(name);
        }
    }
    for root in &roots.repos {
        if let Some(name) = repo_under(path, &root.path, 1) {
            return Some(name);
        }
    }

    // Outside the known roots the path is only a guess, so a scratch checkout is refused first
    if scratch(path) {
        return None;
    }

    path.components()
        .filter_map(|part| part.as_os_str().to_str())
        .find(|part| repos.iter().any(|repo| repo == part))
        .map(str::to_string)
}

fn scratch(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text.is_empty()
        || text == "/"
        || text.starts_with("/tmp/")
        || text.starts_with("/private/tmp/")
        || text.starts_with("/var/tmp/")
        || text.starts_with("/var/folders/")
        || text.starts_with("/private/var/folders/")
        || text.contains("/.claude/jobs/")
}

fn strip_after(path: &Path, marker: &str) -> Option<PathBuf> {
    let text = path.to_string_lossy();
    let (prefix, _) = text.split_once(&format!("/{marker}/"))?;
    Some(PathBuf::from(prefix))
}

/// A task branch is named `gh-task-12-...`, `task-12-...` or `gh-issue-12-...`. A repo slot holding
/// one is a worktree nested inside another worktree and names no repo
static BRANCH_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:gh-)?(?:task|issue)-\d+-").expect("branch name regex"));

fn repo_under(path: &Path, root: &Path, depth: usize) -> Option<String> {
    let rest = path.strip_prefix(root).ok()?;
    if rest.components().count() < depth {
        return None;
    }
    rest.components()
        .next()
        .and_then(|part| part.as_os_str().to_str())
        .filter(|name| !name.starts_with('.') && !BRANCH_NAME.is_match(name))
        .map(str::to_string)
}

/// Fixture paths carry `{{HOME}}` so a test tree can stand in for the real home
#[cfg(test)]
pub(crate) fn with_home(text: &str, home: &Path) -> String {
    text.replace("{{HOME}}", &home.display().to_string())
}

/// The header a request with no token carries, which says that a program sent it and not a page
pub const CLIENT_HEADER: &str = "x-brain-client";

/**
 * Adds the bearer header. A login with no token, as on a network the server trusts, has an empty
 * `token` and sends no `Authorization` header at all. It sends `CLIENT_HEADER`, which the server
 * asks of a caller it takes with no token: a page in a browser cannot add a header of its own to
 * a cross-site request without a preflight, and brain answers none
 **/
pub fn with_token<B>(req: ureq::RequestBuilder<B>, token: &str) -> ureq::RequestBuilder<B> {
    if token.is_empty() {
        req.header(CLIENT_HEADER, env!("CARGO_PKG_VERSION"))
    } else {
        req.header("authorization", format!("Bearer {token}"))
    }
}

/// A host that drops packets would end a connect as a global timeout, which the spool counts against
/// the write. Every agent that sends spooled writes must set this
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// A redirect turns the POST into a GET without the token, so an agent that sends writes returns
/// the 3xx instead, and `send` takes it as unreachable
pub fn no_redirects(timeout: Duration, connect: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(timeout))
        .timeout_connect(Some(connect))
        .build()
        .into()
}

fn collect_agent() -> ureq::Agent {
    no_redirects(Duration::from_secs(60), CONNECT_TIMEOUT)
}

/// A CLI write that flushes and sends under the spool lock ends within this bound, flush and direct
/// post together, since a write that times out is spooled and its key makes a second send harmless
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(4);

/// A capture of a URL waits for the server's page fetch, which ends at 10 s
pub const CAPTURE_URL_TIMEOUT: Duration = Duration::from_secs(14);

/// The CLI waits on a direct write, so it gets the same bound as a CLI read
const DIRECT_TIMEOUT: Duration = Duration::from_secs(10);
