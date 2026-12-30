//! Local copies of the requests the server did not take: session pushes from the collector in
//! `spool/<agent>/`, and agent writes from the bridge and the CLI in `spool/writes/`. A file holds
//! exactly the payload the server would receive, never the token

use std::collections::HashSet;
use std::fmt::{Display, Formatter};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::ops::Range;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{error, fmt, thread};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{BadPush, Push, ServerStatus, Sink, Stats, valid_agent, valid_id, with_token};
use crate::{
    clock,
    read::hook,
    vault::{import, write},
};

/// What a read answers while the server is down
pub const UNREACHABLE: &str = "brain is unreachable, writes are queued locally";

const WRITES: &str = "writes";
/// The extension of the file beside a rejected write that holds why it was rejected
const REASON: &str = "reason";
/// The folder under `spool/`, and the extension, of the marker a parked edit leaves for its bridge
const PARKED: &str = "parked";
const KEY_MAX: usize = 80;
/// A write the server fails this many times in a row moves to `rejected/writes/`
const MAX_FAILS: usize = 8;
/// A spooled write older than this moves to `rejected/writes/` unsent, inside the 30 days the
/// server keeps a settled key, so a write it applied while the client timed out never applies twice
const MAX_AGE: Duration = Duration::from_hours(25 * 24);
/// How long a direct write tries for the spool lock before it spools and returns
const LOCK_WAIT: Duration = Duration::from_millis(100);

/// brain sets this header on every answer under `/api` and on `/mcp`. A proxy's login page,
/// redirect or error page lacks it, so it never sends, refuses or drops a write
pub const BRAIN_HEADER: &str = "x-brain";

/// One agent write the server did not take, as it would have been sent
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpooledWrite {
    /// `mcp`, or an API path such as `api/remember`
    pub path: String,
    /// The MCP protocol version the bridge agreed on, sent as a header
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    pub body: Value,
}

/// brain did not answer: no connection, a timeout or a 5xx
#[derive(Debug)]
pub struct Unreachable(pub String);

impl Display for Unreachable {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "brain is unreachable: {}", self.0)
    }
}

impl error::Error for Unreachable {}

/// Nothing listens: the connection was refused or did not open in time. Only this marks the server
/// down, a 5xx or a read timeout means a server that is up and busy or a write that fails
#[derive(Debug)]
pub struct NoConnection(pub String);

impl Display for NoConnection {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "brain is unreachable: {}", self.0)
    }
}

impl error::Error for NoConnection {}

pub fn unreachable(err: &anyhow::Error) -> bool {
    err.downcast_ref::<Unreachable>().is_some() || no_connection(err)
}

/// A 5xx or a 429 from brain. The write may be fine, so it waits in the spool instead of failing
fn server_failed(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ServerStatus>()
        .is_some_and(|status| status.code >= 500 || status.code == 429)
}

pub fn no_connection(err: &anyhow::Error) -> bool {
    err.downcast_ref::<NoConnection>().is_some()
}

/// Only a connect timeout is exempt from the fail count, so every agent that sends spooled writes
/// must set `session::CONNECT_TIMEOUT`, else an outage ends as `Timeout::Global` and counts
fn connect_error(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::ConnectionFailed | ureq::Error::HostNotFound => true,
        ureq::Error::Timeout(timeout) => {
            matches!(timeout, ureq::Timeout::Resolve | ureq::Timeout::Connect)
        }
        ureq::Error::Io(err) => matches!(
            err.kind(),
            ErrorKind::ConnectionRefused | ErrorKind::NotFound
        ),
        _ => false,
    }
}

/// What the agent reads when its write is spooled
pub fn saved_line(key: &str) -> String {
    format!("queued locally, brain is unreachable, it is sent when brain is back ({key})")
}

/// What the agent reads when its write is spooled first and sent by a background sender. It never
/// says saved, which an agent and the owner both read as on the server
pub fn queued_line(key: &str) -> String {
    format!("queued, sending to brain in the background ({key})")
}

/// What one flush of the write spool did
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WriteStats {
    pub sent: usize,
    /// Stale edits the server parked in its inbox, also counted in `sent`
    pub conflicts: usize,
    pub rejected: usize,
    pub failed: usize,
    /// The flush stopped because the server did not answer
    pub down: bool,
}

/// A write the server refused, as the bridge tells the agent that made it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected {
    pub tool: String,
    pub note: String,
    pub reason: String,
}

/// A spooled edit whose rev was stale, which the server parked in the inbox and did not apply
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parked {
    /// The note the edit was for
    pub note: String,
    /// The inbox note that holds the edit's body
    pub path: String,
}

/// What became of a spooled write
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fate {
    /// Still in the spool
    Waiting,
    Parked(Parked),
    Rejected(Rejected),
    /// None of the above, so the server took it
    Gone,
}

/// What `Spool::write_through` did with the write
#[derive(Debug, PartialEq, Eq)]
pub enum Through {
    /// The body of brain's 2xx
    Sent(String),
    /// Older writes still wait or brain did not answer, so the write waits in the spool
    Spooled,
    /// Another process holds the spool lock, so the write waits for its flush or `brain save`
    Busy,
}

enum Outcome {
    Sent {
        /// The inbox path of a stale edit the server parked
        parked: Option<String>,
    },
    Refused(String),
    /// `down` is a refused connection. `counts` is a failure of this write, not of the server's
    /// auth or rate limit
    Stop {
        down: bool,
        counts: bool,
        error: String,
    },
}

/// Posts one write and returns the body of a 2xx. An answer without `BRAIN_HEADER`, a redirect or
/// a 408 is `Unreachable`, any other status from brain is `ServerStatus`. The agent must not follow
/// redirects, see `session::no_redirects`
pub fn send(agent: &ureq::Agent, base: &str, token: &str, write: &SpooledWrite) -> Result<String> {
    post(agent, base, token, write, Check::Header)
}

/// Posts a read for the bridge. A read cannot send, refuse or drop a write, so an answer without
/// `BRAIN_HEADER` still counts, and a client newer than the server keeps reading
pub fn send_read(
    agent: &ureq::Agent,
    base: &str,
    token: &str,
    write: &SpooledWrite,
) -> Result<String> {
    post(agent, base, token, write, Check::Status)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Check {
    /// Only an answer with `BRAIN_HEADER` is brain's
    Header,
    /// A 2xx without it counts, so a server from before the header still answers reads
    Status,
}

fn post(
    agent: &ureq::Agent,
    base: &str,
    token: &str,
    write: &SpooledWrite,
    check: Check,
) -> Result<String> {
    let url = format!("{}/{}", base.trim_end_matches('/'), write.path);
    let mut req = with_token(agent.post(&url), token).header("content-type", "application/json");
    if write.path == "mcp" {
        req = req.header("accept", "application/json, text/event-stream");
    }
    if let Some(protocol) = &write.protocol {
        req = req.header("mcp-protocol-version", protocol);
    }

    let mut response = req.send(serde_json::to_vec(&write.body)?).map_err(|err| {
        let message = format!("{url}: {err}");
        if connect_error(&err) {
            anyhow::Error::new(NoConnection(message))
        } else {
            anyhow::Error::new(Unreachable(message))
        }
    })?;
    let status = response.status().as_u16();
    let from_brain = response.headers().contains_key(BRAIN_HEADER);
    let body = response
        .body_mut()
        .read_to_string()
        .map_err(|err| Unreachable(format!("read {url}: {err}")))?;
    if !from_brain && (check == Check::Header || !(200..300).contains(&status)) {
        return Err(Unreachable(format!("{url} returned {status} without {BRAIN_HEADER}")).into());
    }

    if status == 408 || (300..400).contains(&status) {
        return Err(Unreachable(format!("{url} returned {status}")).into());
    }

    // A server rolled back to an older release refuses a protocol version it does not know with a
    // 400, and with no header it assumes one it knows, so the write is not rejected for the header
    if status == 400 && write.protocol.is_some() {
        let plain = SpooledWrite {
            protocol: None,
            ..write.clone()
        };
        return post(agent, base, token, &plain, check);
    }

    if !(200..300).contains(&status) {
        return Err(ServerStatus { code: status, body }.into());
    }

    Ok(body)
}

/// An MCP protocol version is a date, `2025-06-18`, so nothing else from a reply or a file reaches
/// the `mcp-protocol-version` header
pub fn valid_protocol(version: &str) -> bool {
    version.len() == 10
        && version.bytes().enumerate().all(|(at, byte)| match at {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        })
}

fn fails_file(path: &Path) -> PathBuf {
    path.with_extension("fails")
}

fn stamp() -> String {
    stamp_at(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default(),
    )
}

/// `now` is the time since the Unix epoch
fn stamp_at(now: Duration) -> String {
    let day = clock::format_utc(now.as_secs()).replace(['-', ':'], "");
    format!("{}{:09}Z", &day[..day.len() - 1], now.subsec_nanos())
}

fn file_key(key: &str) -> String {
    let plain = !key.is_empty()
        && key.len() <= KEY_MAX
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if plain {
        return key.to_string();
    }

    write::sha256_hex(key.as_bytes())[..16].to_string()
}

/// The tool or API write a spooled request makes
fn write_kind(write: &SpooledWrite) -> &str {
    if write.path == "mcp" {
        return write.body["params"]["name"].as_str().unwrap_or("");
    }

    write.path.strip_prefix("api/").unwrap_or(&write.path)
}

/// An edit that waits in the spool can meet a newer rev, and the server parks it instead of failing
fn mark_spooled(write: &mut SpooledWrite) {
    if write_kind(write) != "edit" {
        return;
    }

    let target = if write.path == "mcp" {
        &mut write.body["params"]["arguments"]
    } else {
        &mut write.body
    };
    if let Some(args) = target.as_object_mut() {
        args.insert("spooled".into(), Value::Bool(true));
    }
}

/// The note a spooled write names: its name, its id, or the project or path it writes to
fn write_target(write: &SpooledWrite) -> String {
    let args = if write.path == "mcp" {
        &write.body["params"]["arguments"]
    } else {
        &write.body
    };
    ["name", "id", "project", "path", "target", "date"]
        .iter()
        .find_map(|field| args[*field].as_str())
        .unwrap_or_default()
        .to_string()
}

/// The `.json` files of a folder, sorted by name
fn json_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(files) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = files
        .flatten()
        .map(|file| file.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .collect();
    out.sort();
    out
}

pub(crate) fn messages(body: &str) -> Result<Vec<Value>> {
    if body.lines().any(|line| line.starts_with("data:")) {
        let mut out = Vec::new();
        for data in body.lines().filter_map(|line| line.strip_prefix("data:")) {
            let data = data.trim();
            if data.is_empty() {
                continue;
            }

            out.push(serde_json::from_str(data).context("brain server event is not JSON")?);
        }
        return Ok(out);
    }

    let body = body.trim();
    if body.is_empty() {
        return Ok(Vec::new());
    }

    Ok(vec![
        serde_json::from_str(body).context("brain server response is not JSON")?,
    ])
}

/// The inbox path in the answer to a stale spooled edit, which the server parks and answers as a success
fn parked_path(text: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(text).ok()?;
    (value["status"] == json!("conflict"))
        .then(|| value["path"].as_str().unwrap_or_default().to_string())
}

/// A tool error comes back in a 200, so the MCP reply decides what the flush does
fn mcp_outcome(kind: &str, body: &str) -> Outcome {
    let reply = match messages(body) {
        Ok(replies) => replies.into_iter().next().unwrap_or(Value::Null),
        Err(err) => {
            return Outcome::Stop {
                down: false,
                counts: true,
                error: format!("{err:#}"),
            };
        }
    };
    if let Some(error) = reply.get("error") {
        return Outcome::Refused(error.to_string());
    }

    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    if reply["result"]["isError"] != json!(true) {
        return Outcome::Sent {
            parked: parked_path(text),
        };
    }

    if kind == "forget" && text.starts_with("not found") {
        return Outcome::Sent { parked: None };
    }

    if text.starts_with("error:") || text.starts_with("internal error") {
        return Outcome::Stop {
            down: false,
            counts: true,
            error: text.to_string(),
        };
    }

    if text.starts_with("unauthorized") {
        return Outcome::Stop {
            down: false,
            counts: false,
            error: text.to_string(),
        };
    }

    Outcome::Refused(text.to_string())
}

fn outcome(write: &SpooledWrite, result: Result<String>) -> Outcome {
    let kind = write_kind(write);
    match result {
        Ok(body) if write.path == "mcp" => mcp_outcome(kind, &body),
        Ok(body) => Outcome::Sent {
            parked: parked_path(&body),
        },
        Err(err) => match err.downcast_ref::<ServerStatus>() {
            Some(status) if status.code == 404 && kind == "forget" => {
                Outcome::Sent { parked: None }
            }
            // A 403 is the server's answer to this write, as a refused MCP tool call is, so it
            // falls through to `Refused`. A 401 or a 429 is about the token or the moment
            Some(status) if matches!(status.code, 401 | 429) => Outcome::Stop {
                down: false,
                counts: false,
                error: format!("{err:#}"),
            },
            Some(status) if status.code >= 500 => Outcome::Stop {
                down: false,
                counts: true,
                error: format!("{err:#}"),
            },
            Some(_) => Outcome::Refused(format!("{err:#}")),
            // Only an answer from brain counts, an outage behind a proxy never rejects a write
            None => Outcome::Stop {
                down: no_connection(&err),
                counts: false,
                error: format!("{err:#}"),
            },
        },
    }
}

#[derive(Debug, Clone)]
pub struct Spool {
    root: PathBuf,
}

/// What `brain collect --status` prints
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Status {
    pub count: usize,
    pub writes: usize,
    pub rejected: usize,
    /// Modified time of the oldest spooled file, in Unix seconds
    pub oldest: Option<u64>,
}

struct Entry {
    agent: String,
    id: String,
    path: PathBuf,
    mtime: u64,
}

impl Spool {
    /// `root` is the brain state folder, which holds `spool/` and `collect.log`
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn from_env() -> Option<Self> {
        hook::state_dir().map(Self::new)
    }

    fn dir(&self) -> PathBuf {
        self.root.join("spool")
    }

    fn path(&self, agent: &str, id: &str) -> PathBuf {
        self.dir().join(agent).join(format!("{id}.json"))
    }

    /// Replaces any earlier file of the same session
    pub fn store(&self, push: &Push) -> Result<()> {
        if !valid_agent(&push.agent) || !valid_id(&push.id) {
            return Err(BadPush.into());
        }
        let path = self.path(&push.agent, &push.id);
        let parent = path.parent().context("spool path")?;
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .with_context(|| format!("create {}", parent.display()))?;
        write_private(&path, &serde_json::to_vec(push)?)
    }

    pub fn remove(&self, agent: &str, id: &str) {
        if valid_agent(agent) && valid_id(id) {
            let _ = fs::remove_file(self.path(agent, id));
        }
    }

    /// Oldest first
    fn entries(&self) -> Vec<Entry> {
        let mut out = Vec::new();
        let Ok(agents) = fs::read_dir(self.dir()) else {
            return out;
        };
        for agent in agents.flatten() {
            let name = agent.file_name().to_string_lossy().into_owned();
            if !valid_agent(&name) {
                continue;
            }
            let Ok(files) = fs::read_dir(agent.path()) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    continue;
                }
                let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                    continue;
                };
                let mtime = import::mtime_secs(&path).unwrap_or(0);
                out.push(Entry {
                    agent: name.clone(),
                    id: id.to_string(),
                    path,
                    mtime: u64::try_from(mtime).unwrap_or(0),
                });
            }
        }
        out.sort_by(|a, b| (a.mtime, &a.agent, &a.id).cmp(&(b.mtime, &b.agent, &b.id)));
        out
    }

    fn writes_dir(&self) -> PathBuf {
        self.dir().join(WRITES)
    }

    /// Saves a write for a later flush and returns its file stem, `<time>-<key>`, which names this
    /// one write even when a key is used again. The flush sends the oldest name first
    pub fn store_write(&self, key: &str, write: &SpooledWrite) -> Result<String> {
        // The raw clock would sort a write made after a step back before the writes it follows
        self.store_write_at(&self.next_stamp(), key, write)
    }

    fn store_write_at(&self, stamp: &str, key: &str, write: &SpooledWrite) -> Result<String> {
        let mut write = write.clone();
        mark_spooled(&mut write);
        let dir = self.writes_dir();
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("create {}", dir.display()))?;
        let name = format!("{stamp}-{}", file_key(key));
        write_private(
            &dir.join(format!("{name}.json")),
            &serde_json::to_vec(&write)?,
        )?;
        self.log("spooled", &format!("write/{name}"), write_kind(&write));
        Ok(name)
    }

    /// The clock stamp, raised above the newest file name when the clock stepped back, so this write
    /// never sorts before an older one, also when two writes read the clock in the same tick
    fn next_stamp(&self) -> String {
        let now = stamp();
        let newest = self.write_files().last().and_then(|path| {
            path.file_name()?
                .to_str()?
                .split('-')
                .next()
                .map(String::from)
        });
        match newest {
            // A trailing digit sorts above the `-` that follows a stamp in a file name
            Some(newest) if newest >= now => format!("{newest}0"),
            _ => now,
        }
    }

    /// Spooled writes, oldest first
    fn write_files(&self) -> Vec<PathBuf> {
        json_files(&self.writes_dir())
    }

    /// Spooled writes named below `before`, which is a stamp, or all of them for None
    fn write_files_before(&self, before: Option<&str>) -> Vec<PathBuf> {
        let mut files = self.write_files();
        if let Some(before) = before {
            files.retain(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name < before)
            });
        }
        files
    }

    fn has_writes_before(&self, before: &str) -> bool {
        !self.write_files_before(Some(before)).is_empty()
    }

    pub fn has_writes(&self) -> bool {
        !self.write_files().is_empty()
    }

    /**
     * Sends each spooled write, oldest first, and deletes it only once the server took it. A
     * server that does not answer stops the flush with the rest kept. A write the server refuses
     * moves to `rejected/writes/`, so it never blocks the queue
     **/
    pub fn flush_writes(&self, send: &dyn Fn(&SpooledWrite) -> Result<String>) -> WriteStats {
        // Writes keep their order across the bridge, the CLI and the collect timer
        match self.lock_writes() {
            Ok(_lock) => self.flush_locked(send, None),
            Err(err) => self.lock_failed(&err),
        }
    }

    /**
     * Flushes the spool, then sends `write` with `direct` under the same lock, so a write from
     * another process cannot pass it. While older writes still wait, or brain does not answer,
     * `write` is spooled under the lock. A lock held past `LOCK_WAIT` spools it at once
     **/
    pub fn write_through(
        &self,
        send: &dyn Fn(&SpooledWrite) -> Result<String>,
        direct: &dyn Fn(&SpooledWrite) -> Result<String>,
        key: &str,
        write: &SpooledWrite,
    ) -> Result<Through> {
        let _lock = match self.try_lock_writes() {
            Ok(Some(lock)) => lock,
            Ok(None) => {
                self.store_write(key, write)?;
                return Ok(Through::Busy);
            }
            Err(err) => {
                self.lock_failed(&err);
                self.store_write(key, write)?;
                return Ok(Through::Busy);
            }
        };
        // Taken under the lock, so a write that finds the lock busy later cannot sort before this one
        let stamp = self.next_stamp();
        // Only writes older than this one go first, a newer one spooled meanwhile stays behind it
        let stats = self.flush_locked(send, Some(&stamp));
        if stats.failed > 0 || stats.down || self.has_writes_before(&stamp) {
            self.store_write_at(&stamp, key, write)?;
            return Ok(Through::Spooled);
        }

        match direct(write) {
            Ok(body) => Ok(Through::Sent(body)),
            Err(err) if unreachable(&err) || server_failed(&err) => {
                self.store_write_at(&stamp, key, write)?;
                Ok(Through::Spooled)
            }
            Err(err) => Err(err),
        }
    }

    fn lock_failed(&self, err: &anyhow::Error) -> WriteStats {
        self.log("failed", "write/lock", &format!("{err:#}"));
        WriteStats {
            failed: 1,
            ..WriteStats::default()
        }
    }

    /// `before` is a stamp, and only files named below it are sent
    fn flush_locked(
        &self,
        send: &dyn Fn(&SpooledWrite) -> Result<String>,
        before: Option<&str>,
    ) -> WriteStats {
        let mut stats = WriteStats::default();
        let mut seen = HashSet::new();
        loop {
            let fresh: Vec<PathBuf> = self
                .write_files_before(before)
                .into_iter()
                .filter(|path| seen.insert(path.clone()))
                .collect();
            if fresh.is_empty() {
                return stats;
            }

            if !self.flush_files(fresh, send, &mut stats) {
                return stats;
            }
        }
    }

    fn lock_writes(&self) -> Result<fs::File> {
        let (file, path) = self.lock_file()?;
        file.lock()
            .with_context(|| format!("lock {}", path.display()))?;
        Ok(file)
    }

    /// None when another process still holds the lock after `LOCK_WAIT`
    fn try_lock_writes(&self) -> Result<Option<fs::File>> {
        let (file, path) = self.lock_file()?;
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(file)),
                Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(fs::TryLockError::WouldBlock) => return Ok(None),
                Err(fs::TryLockError::Error(err)) => {
                    return Err(err).with_context(|| format!("lock {}", path.display()));
                }
            }
        }
    }

    fn lock_file(&self) -> Result<(fs::File, PathBuf)> {
        let dir = self.dir();
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("create {}", dir.display()))?;
        let path = dir.join("writes.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        Ok((file, path))
    }

    /// False when the flush stopped, so the rest waits for the next one
    fn flush_files(
        &self,
        files: Vec<PathBuf>,
        send: &dyn Fn(&SpooledWrite) -> Result<String>,
        stats: &mut WriteStats,
    ) -> bool {
        for path in files {
            let name = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("unknown")
                .to_string();
            let subject = format!("write/{name}");
            if too_old(&path) {
                let reason = "older than 25 days, past the server's key window, never sent";
                stats.rejected += 1;
                self.log("rejected", &subject, reason);
                if let Err(moved) = self.reject_write(&path, reason) {
                    eprintln!("brain: cannot move {subject} aside: {moved:#}");
                }
                let _ = fs::remove_file(fails_file(&path));
                continue;
            }

            let read = fs::read(&path)
                .map_err(anyhow::Error::from)
                .and_then(|bytes| Ok(serde_json::from_slice::<SpooledWrite>(&bytes)?));
            let result = match &read {
                Ok(write) => outcome(write, send(write)),
                Err(err) => Outcome::Refused(format!("read spooled file: {err:#}")),
            };
            match result {
                Outcome::Sent { parked } => {
                    stats.sent += 1;
                    if let Some(inbox) = parked {
                        stats.conflicts += 1;
                        self.log(
                            "conflict",
                            &subject,
                            "the note moved on, parked in the inbox",
                        );
                        // Written before the write is deleted, so its bridge never reads it as sent
                        let note = read.as_ref().map(write_target).unwrap_or_default();
                        self.mark_parked(&name, &Parked { note, path: inbox });
                    }
                    self.log("flushed", &subject, "");
                    let _ = fs::remove_file(&path);
                    let _ = fs::remove_file(fails_file(&path));
                }
                Outcome::Refused(error) => {
                    stats.rejected += 1;
                    self.log("rejected", &subject, &error);
                    if let Err(moved) = self.reject_write(&path, &error) {
                        eprintln!("brain: cannot move {subject} aside: {moved:#}");
                    }
                    let _ = fs::remove_file(fails_file(&path));
                }
                Outcome::Stop {
                    down,
                    counts,
                    error,
                } => {
                    stats.down = down;
                    if counts && Self::count_fail(&path) >= MAX_FAILS {
                        let reason = format!("failed {MAX_FAILS} times in a row, last: {error}");
                        stats.rejected += 1;
                        self.log("rejected", &subject, &reason);
                        if let Err(moved) = self.reject_write(&path, &reason) {
                            eprintln!("brain: cannot move {subject} aside: {moved:#}");
                        }
                        let _ = fs::remove_file(fails_file(&path));
                        continue;
                    }

                    stats.failed += 1;
                    self.log("failed", &subject, &error);
                    return false;
                }
            }
        }
        true
    }

    /// Failures of one spooled write so far, kept in a file beside it so a new process keeps count
    fn count_fail(path: &Path) -> usize {
        let file = fails_file(path);
        let fails = fs::read_to_string(&file)
            .ok()
            .and_then(|text| text.trim().parse::<usize>().ok())
            .unwrap_or(0)
            + 1;
        let _ = write_private(&file, fails.to_string().as_bytes());
        fails
    }

    fn rejected_dir(&self) -> PathBuf {
        self.dir().join("rejected").join(WRITES)
    }

    /// The reason lands beside the write before the write moves, so a reader of one finds the other
    fn reject_write(&self, path: &Path, reason: &str) -> Result<()> {
        let dir = self.rejected_dir();
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("create {}", dir.display()))?;
        let to = dir.join(path.file_name().context("spool file name")?);
        if let Err(err) = write_private(&to.with_extension(REASON), reason.as_bytes()) {
            eprintln!("brain: cannot save why a write was rejected: {err:#}");
        }
        fs::rename(path, &to).with_context(|| format!("move {}", path.display()))
    }

    fn parked_file(&self, stem: &str) -> PathBuf {
        self.dir().join(PARKED).join(format!("{stem}.{PARKED}"))
    }

    /// Leaves a marker for the bridge that made the edit, which tells its agent and removes it
    fn mark_parked(&self, stem: &str, parked: &Parked) {
        let file = self.parked_file(stem);
        let saved = file
            .parent()
            .context("spool path")
            .and_then(|dir| Ok(DirBuilder::new().recursive(true).mode(0o700).create(dir)?))
            .and_then(|()| write_private(&file, &serde_json::to_vec(parked)?));
        if let Err(err) = saved {
            eprintln!("brain: cannot note that an edit was parked: {err:#}");
        }
    }

    /// Called once the agent was told of the parked edit `stem` names
    pub fn clear_parked(&self, stem: &str) {
        let _ = fs::remove_file(self.parked_file(stem));
    }

    /// Where the write `store_write` named `stem` is now. The stem and not the key, since a key can
    /// be used again and the rejected copy of the first write stays on disk
    pub fn fate(&self, stem: &str) -> Fate {
        let file = format!("{stem}.json");
        // Waiting is checked first, since a write only ever moves from waiting to another state
        if self.writes_dir().join(&file).exists() {
            return Fate::Waiting;
        }

        let parked = fs::read(self.parked_file(stem))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Parked>(&bytes).ok());
        if let Some(parked) = parked {
            return Fate::Parked(parked);
        }

        let path = self.rejected_dir().join(&file);
        if !path.exists() {
            return Fate::Gone;
        }

        let write = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<SpooledWrite>(&bytes).ok());
        let reason = fs::read_to_string(path.with_extension(REASON)).unwrap_or_default();
        Fate::Rejected(Rejected {
            tool: write
                .as_ref()
                .map(|write| write_kind(write).to_string())
                .unwrap_or_default(),
            note: write.as_ref().map(write_target).unwrap_or_default(),
            reason,
        })
    }

    /// The last tool list the server sent, so an agent that starts while brain is down has its tools
    pub fn save_tools(&self, list: &Value) {
        let saved = DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.root)
            .map_err(anyhow::Error::from)
            .and_then(|()| {
                write_private(&self.root.join("tools.json"), &serde_json::to_vec(list)?)
            });
        if let Err(err) = saved {
            eprintln!("brain: cannot save the tool list: {err:#}");
        }
    }

    pub fn tools(&self) -> Option<Value> {
        serde_json::from_slice(&fs::read(self.root.join("tools.json")).ok()?).ok()
    }

    /// The protocol version the server last chose in `initialize`, which it accepts in the header
    pub fn save_protocol(&self, version: &str) {
        let saved = DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.root)
            .map_err(anyhow::Error::from)
            .and_then(|()| write_private(&self.root.join("protocol"), version.as_bytes()));
        if let Err(err) = saved {
            eprintln!("brain: cannot save the protocol version: {err:#}");
        }
    }

    pub fn protocol(&self) -> Option<String> {
        let version = fs::read_to_string(self.root.join("protocol")).ok()?;
        let version = version.trim();
        valid_protocol(version).then(|| version.to_string())
    }

    pub fn status(&self) -> Status {
        let entries = self.entries();
        let rejected = fs::read_dir(self.dir().join("rejected")).map_or(0, |agents| {
            agents
                .flatten()
                .map(|agent| json_files(&agent.path()).len())
                .sum()
        });
        Status {
            count: entries.len(),
            writes: self.write_files().len(),
            rejected,
            oldest: entries
                .iter()
                .map(|entry| entry.mtime)
                .chain(
                    self.write_files()
                        .iter()
                        .filter_map(|path| import::mtime_secs(path).ok())
                        .filter_map(|mtime| u64::try_from(mtime).ok()),
                )
                .min(),
        }
    }

    fn reject(&self, entry: &Entry) -> Result<()> {
        let dir = self.dir().join("rejected").join(&entry.agent);
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("create {}", dir.display()))?;
        let to = dir.join(format!("{}.json", entry.id));
        fs::rename(&entry.path, &to).with_context(|| format!("move {}", entry.path.display()))
    }

    /// One line per event. A log that cannot be written never stops a run
    pub fn log(&self, event: &str, subject: &str, error: &str) {
        let line = format!(
            "{} {event} {subject} {}\n",
            clock::now_utc(),
            error.split_whitespace().collect::<Vec<_>>().join(" ")
        );
        let appended = DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.root)
            .and_then(|()| {
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .mode(0o600)
                    .open(self.root.join("collect.log"))
            })
            .and_then(|mut file| file.write_all(line.as_bytes()));
        if let Err(err) = appended {
            eprintln!("collect: cannot write the log: {err}");
        }
    }

    /// Pushes each spooled file, oldest first, and deletes it once the server took it. A connection
    /// error or a 5xx stops the flush. A bad payload moves aside, so it never blocks the queue
    pub(super) fn flush(&self, sink: &dyn Sink, stats: &mut Stats) {
        for entry in self.entries() {
            let subject = format!("{}/{}", entry.agent, entry.id);
            let push = fs::read(&entry.path)
                .map_err(anyhow::Error::from)
                .and_then(|bytes| Ok(serde_json::from_slice::<Push>(&bytes)?));
            let result = match push {
                Ok(push) if push.agent == entry.agent && push.id == entry.id => sink.push(push),
                Ok(_) => Err(BadPush.into()),
                Err(err) => Err(err.context("read spooled file").context(BadPush)),
            };
            match result {
                Ok(_) => {
                    stats.flushed += 1;
                    self.log("flushed", &subject, "");
                    let _ = fs::remove_file(&entry.path);
                }
                Err(err) if bad_payload(&err) => {
                    stats.rejected += 1;
                    self.log("rejected", &subject, &format!("{err:#}"));
                    if let Err(moved) = self.reject(&entry) {
                        eprintln!("collect: cannot move {subject} aside: {moved:#}");
                    }
                }
                Err(err) => {
                    stats.failed += 1;
                    self.log("failed", &subject, &format!("{err:#}"));
                    eprintln!("collect: flush {subject} failed: {err:#}");
                    return;
                }
            }
        }
    }
}

/// A 4xx means the server will never take this payload, a 403 included. 401, 408 and 429 are
/// about the token or the moment, so they stop the flush and keep the file
pub(super) fn bad_payload(err: &anyhow::Error) -> bool {
    if err.downcast_ref::<BadPush>().is_some() {
        return true;
    }
    err.downcast_ref::<ServerStatus>().is_some_and(|status| {
        (400..500).contains(&status.code) && !matches!(status.code, 401 | 408 | 429)
    })
}

/// The server refused this session for this token, so sending it again gets the same answer
pub(super) fn forbidden(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ServerStatus>()
        .is_some_and(|status| status.code == 403)
}

/// The age comes from the `<time>` prefix of the name, since a copy without times resets the mtime
fn too_old(path: &Path) -> bool {
    let named = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(stamp_secs);
    if let Some(secs) = named {
        return clock::now_secs().saturating_sub(secs) > MAX_AGE.as_secs();
    }

    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|mtime| mtime.elapsed().ok())
        .is_some_and(|age| age > MAX_AGE)
}

/// Reads `YYYYMMDDTHHMMSS` off the front of a spool file name
fn stamp_secs(name: &str) -> Option<u64> {
    let head = name.get(..15)?;
    if head.as_bytes()[8] != b'T'
        || !head
            .bytes()
            .enumerate()
            .all(|(i, b)| i == 8 || b.is_ascii_digit())
    {
        return None;
    }

    let num = |range: Range<usize>| head[range].parse::<u32>().ok();
    let (year, month, day) = (num(0..4)?, num(4..6)?, num(6..8)?);
    let (hour, min, sec) = (num(9..11)?, num(11..13)?, num(13..15)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }

    let days = u64::try_from(clock::days_from_civil(
        i32::try_from(year).ok()?,
        month,
        day,
    ))
    .ok()?;
    Some(days * 86_400 + u64::from(hour) * 3600 + u64::from(min) * 60 + u64::from(sec))
}

// The payload is the session text, so the file is created 0600 before any byte is written
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    let _ = fs::remove_file(&tmp);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("create {}", tmp.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("write {}", tmp.display()))?;
    file.sync_all()
        .with_context(|| format!("sync {}", tmp.display()))?;
    drop(file);
    fs::rename(&tmp, path).with_context(|| format!("rename {}", tmp.display()))
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::Sender;
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime};

    use super::*;
    use crate::clock;
    use crate::testing::{BLOCKED, NO_WAIT};

    #[test]
    fn a_saved_protocol_that_is_not_a_version_never_reaches_a_header() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path().to_path_buf());
        assert_eq!(spool.protocol(), None);
        spool.save_protocol("2025-06-18");
        assert_eq!(spool.protocol().as_deref(), Some("2025-06-18"));
        for bad in ["", " \n", "2025-06-18\r\nx-evil: 1", "{\"tools\":[]}"] {
            fs::write(dir.path().join("protocol"), bad).unwrap();
            assert_eq!(spool.protocol(), None, "{bad:?}");
        }
    }

    fn spool_with_write(dir: &Path) -> Spool {
        let spool = Spool::new(dir.to_path_buf());
        let write = SpooledWrite {
            path: "api/remember".into(),
            protocol: None,
            body: json!({ "name": "poison" }),
        };
        spool.store_write("poison", &write).unwrap();
        spool
    }

    #[test]
    fn a_write_that_always_gets_a_500_moves_aside_and_never_marks_brain_down() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool_with_write(dir.path());
        let failing = |_: &SpooledWrite| -> Result<String> {
            Err(ServerStatus {
                code: 500,
                body: r#"{"error":"boom"}"#.into(),
            }
            .into())
        };
        for _ in 1..MAX_FAILS {
            let stats = spool.flush_writes(&failing);
            assert_eq!((stats.failed, stats.rejected, stats.down), (1, 0, false));
            assert!(spool.has_writes());
        }

        let stats = spool.flush_writes(&failing);
        assert_eq!((stats.rejected, stats.down), (1, false));
        assert!(!spool.has_writes());
        assert_eq!(spool.status().rejected, 1);
        let log = fs::read_to_string(dir.path().join("collect.log")).unwrap();
        assert!(log.contains(" rejected write/"), "{log}");
    }

    /// The server prunes a settled key after 30 days, so an older replay would apply again
    #[test]
    fn a_spooled_write_with_no_time_in_its_name_ages_by_its_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool_with_write(dir.path());
        let named = spool.write_files().remove(0);
        let path = named.with_file_name("legacy.json");
        fs::rename(&named, &path).unwrap();
        let old = SystemTime::now() - Duration::from_hours(26 * 24);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let sent = Cell::new(0);
        let send = |_: &SpooledWrite| -> Result<String> {
            sent.set(sent.get() + 1);
            Ok("{}".into())
        };
        let stats = spool.flush_writes(&send);
        assert_eq!((stats.sent, stats.rejected), (0, 1));
        assert_eq!(sent.get(), 0);
        assert!(!spool.has_writes());
        let rejected = dir.path().join("spool").join("rejected").join(WRITES);
        assert_eq!(json_files(&rejected).len(), 1);
        let log = fs::read_to_string(dir.path().join("collect.log")).unwrap();
        assert!(log.contains("older than 25 days"), "{log}");
    }

    #[test]
    fn a_spooled_write_ages_by_its_name_when_a_copy_resets_the_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path().to_path_buf());
        let write = SpooledWrite {
            path: "api/remember".into(),
            protocol: None,
            body: json!({ "name": "copied" }),
        };
        let forty_days = clock::now_secs() - 40 * 86_400;
        let stamp = clock::format_utc(forty_days).replace(['-', ':'], "");
        let stamp = format!("{}000000000Z", &stamp[..stamp.len() - 1]);
        spool.store_write_at(&stamp, "copied", &write).unwrap();
        let sent = Cell::new(0);
        let send = |_: &SpooledWrite| -> Result<String> {
            sent.set(sent.get() + 1);
            Ok("{}".into())
        };
        let stats = spool.flush_writes(&send);
        assert_eq!((stats.sent, stats.rejected), (0, 1));
        assert_eq!(sent.get(), 0);
        let rejected = dir.path().join("spool").join("rejected").join(WRITES);
        assert_eq!(json_files(&rejected).len(), 1);
    }

    #[test]
    fn a_proxy_502_never_rejects_a_write_however_long_the_outage() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool_with_write(dir.path());
        let bad_gateway = |_: &SpooledWrite| -> Result<String> {
            Err(Unreachable("http://brain/api/remember returned 502".into()).into())
        };
        for _ in 0..MAX_FAILS * 3 {
            let stats = spool.flush_writes(&bad_gateway);
            assert_eq!((stats.failed, stats.rejected), (1, 0));
        }

        assert!(spool.has_writes());
        assert_eq!(spool.status().rejected, 0);
    }

    #[test]
    fn a_write_brain_answers_with_a_400_is_rejected_with_a_log_line() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool_with_write(dir.path());
        let bad = |_: &SpooledWrite| -> Result<String> {
            Err(ServerStatus {
                code: 400,
                body: r#"{"error":"bad"}"#.into(),
            }
            .into())
        };
        let stats = spool.flush_writes(&bad);
        assert_eq!(stats.rejected, 1);
        assert_eq!(spool.status().rejected, 1);
        let log = fs::read_to_string(dir.path().join("collect.log")).unwrap();
        assert!(log.contains(" rejected write/"), "{log}");
    }

    struct Server {
        base: String,
        seen: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    /// One answer of the test server. `brain` sets `BRAIN_HEADER`, `head` holds extra header lines
    struct Reply {
        status: u16,
        brain: bool,
        head: &'static str,
        body: &'static str,
    }

    fn brain(status: u16, body: &'static str) -> Reply {
        Reply {
            status,
            brain: true,
            head: "",
            body,
        }
    }

    fn proxy(status: u16, head: &'static str, body: &'static str) -> Reply {
        Reply {
            status,
            brain: false,
            head,
            body,
        }
    }

    /// Answers each request with `reply(body)`, and records the request bodies in order
    fn serve(reply: impl Fn(&str) -> Reply + Send + 'static) -> Server {
        serve_requests(move |_, body| reply(body))
    }

    /// Answers each request with `reply(request line, body)`
    fn serve_requests(reply: impl Fn(&str, &str) -> Reply + Send + 'static) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (log, halt) = (Arc::clone(&seen), Arc::clone(&stop));
        // The server stops when the test drops it, also on a panic, and never at a time a slow
        // machine can reach while the test still sends
        thread::spawn(move || {
            while !halt.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                // The timeout only ends a client that never sends, so a slow request keeps its body
                stream.set_read_timeout(Some(BLOCKED)).unwrap();
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let (line, body) = loop {
                    let n = stream.read(&mut chunk).unwrap_or(0);
                    raw.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&raw).into_owned();
                    if let Some((head, rest)) = text.split_once("\r\n\r\n") {
                        let want = head
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|len| len.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if rest.len() >= want || n == 0 {
                            let line = head.lines().next().unwrap_or("").to_string();
                            break (line, rest.to_string());
                        }
                    } else if n == 0 {
                        break (String::new(), String::new());
                    }
                };
                let answer = reply(&line, &body);
                log.lock().unwrap().push(body);
                let marker = if answer.brain {
                    format!("{BRAIN_HEADER}: 1\r\n")
                } else {
                    String::new()
                };
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {} x\r\n{marker}{}Content-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        answer.status,
                        answer.head,
                        answer.body.len(),
                        answer.body
                    )
                    .as_bytes(),
                );
            }
        });
        Server { base, seen, stop }
    }

    #[test]
    fn a_write_brain_forbids_moves_aside_and_the_writes_behind_it_are_sent() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path().to_path_buf());
        let store = |key: &str, name: &str| {
            let write = SpooledWrite {
                path: "api/memory".into(),
                protocol: None,
                body: json!({ "name": name }),
            };
            spool.store_write(key, &write).unwrap()
        };
        let stems = ["first", "second", "third"].map(|name| store(name, name));
        let agent = super::super::collect_agent();
        let server = serve(|body| {
            if body.contains("first") {
                brain(403, r#"{"error":"forbidden"}"#)
            } else {
                brain(200, "{}")
            }
        });
        let stats = spool.flush_writes(&|write| send(&agent, &server.base, "t", write));
        assert_eq!(
            (stats.sent, stats.rejected, stats.failed, stats.down),
            (2, 1, 0, false)
        );
        assert!(!spool.has_writes());
        let rejected = dir.path().join("spool").join("rejected").join(WRITES);
        assert_eq!(json_files(&rejected).len(), 1);
        // The reason is kept beside the write, for the bridge to tell the agent that made it
        let refused = |fate: &Fate| matches!(fate, Fate::Rejected(told) if told.tool == "memory" && told.note == "first" && told.reason.contains("403"));
        let first = spool.fate(&stems[0]);
        assert!(refused(&first), "{first:?}");
        assert_eq!(spool.fate(&stems[1]), Fate::Gone);
        assert_eq!(spool.status().rejected, 1);
        assert_eq!(server.seen.lock().unwrap().len(), 3);
        // The same key again names a new write, which the rejected copy of the first never speaks for
        let again = store("first", "fixed");
        assert_eq!(spool.fate(&again), Fate::Waiting);
        let stats = spool.flush_writes(&|write| send(&agent, &server.base, "t", write));
        assert_eq!((stats.sent, stats.rejected), (1, 0));
        assert_eq!(spool.fate(&again), Fate::Gone);
        assert!(refused(&spool.fate(&stems[0])));
        let log = fs::read_to_string(dir.path().join("collect.log")).unwrap();
        assert!(log.contains(" rejected write/"), "{log}");
        assert!(log.contains("returned 403"), "{log}");
    }

    /// A token that expired or was revoked refuses every write, so none of them moves aside
    #[test]
    fn a_401_stops_the_flush_and_keeps_every_write() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool_with_write(dir.path());
        let unauthorized = |_: &SpooledWrite| -> Result<String> {
            Err(ServerStatus {
                code: 401,
                body: r#"{"error":"unauthorized"}"#.into(),
            }
            .into())
        };
        for _ in 0..MAX_FAILS * 2 {
            let stats = spool.flush_writes(&unauthorized);
            assert_eq!((stats.failed, stats.rejected), (1, 0));
        }
        assert!(spool.has_writes());
        assert_eq!(spool.status().rejected, 0);
    }

    #[test]
    fn send_counts_an_answer_from_brain_and_never_one_from_a_proxy() {
        let write = SpooledWrite {
            path: "api/remember".into(),
            protocol: None,
            body: json!({ "name": "x" }),
        };
        let agent = super::super::collect_agent();
        let answers = [
            (500, r#"{"error":"internal error"}"#),
            (502, "Bad Gateway"),
            (503, "brain is stopping"),
            (504, ""),
            (408, ""),
            (404, "404 page not found"),
            (400, r#"{"error":"bad"}"#),
        ];
        for (status, body) in answers {
            let from_brain = status == 500 || status == 400;
            let server = serve(move |_| {
                if from_brain {
                    brain(status, body)
                } else {
                    proxy(status, "", body)
                }
            });
            let err = send(&agent, &server.base, "t", &write).unwrap_err();
            let kind = if status == 500 || status == 400 {
                err.downcast_ref::<ServerStatus>().map(|s| s.code)
            } else {
                assert!(
                    err.downcast_ref::<Unreachable>().is_some(),
                    "{status}: {err:#}"
                );
                None
            };
            let counts = matches!(
                outcome(&write, Err(err)),
                Outcome::Stop { counts: true, .. } | Outcome::Refused(_)
            );
            assert_eq!(counts, status == 500 || status == 400, "{status} {kind:?}");
        }
    }

    #[test]
    fn five_writes_behind_a_502_proxy_land_once_and_in_order_when_brain_returns() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path().to_path_buf());
        for n in 1..=5 {
            let write = SpooledWrite {
                path: "api/remember".into(),
                protocol: None,
                body: json!({ "name": format!("w{n}") }),
            };
            spool.store_write(&format!("w{n}"), &write).unwrap();
        }
        let up = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&up);
        let server = serve(move |_| {
            if flag.load(Ordering::SeqCst) {
                brain(200, "{}")
            } else {
                proxy(502, "", "Bad Gateway")
            }
        });
        let agent = super::super::collect_agent();
        let flush = || spool.flush_writes(&|write| send(&agent, &server.base, "t", write));

        // 10 minutes of the 1, 2, 4 ... 60 s backoff is about 15 flushes, the loop sends far more
        for _ in 0..MAX_FAILS * 4 {
            let stats = flush();
            assert_eq!((stats.failed, stats.rejected), (1, 0));
        }
        assert_eq!(spool.status().rejected, 0);

        up.store(true, Ordering::SeqCst);
        assert_eq!(flush().sent, 5);
        assert!(!spool.has_writes());
        assert_eq!(spool.status().rejected, 0);
        let seen = server.seen.lock().unwrap();
        let landed: Vec<&String> = seen.iter().rev().take(5).rev().collect();
        for (n, body) in landed.iter().enumerate() {
            assert!(body.contains(&format!("\"w{}\"", n + 1)), "{landed:?}");
        }
    }

    fn three_spooled(dir: &Path) -> Spool {
        let spool = Spool::new(dir.to_path_buf());
        for n in 1..=3 {
            let write = SpooledWrite {
                path: "api/remember".into(),
                protocol: None,
                body: json!({ "name": format!("w{n}") }),
            };
            spool.store_write(&format!("w{n}"), &write).unwrap();
        }
        spool
    }

    /// The bridge and the CLI spool through `store_write`, and a clock that steps back between a
    /// note and its edit must not send the edit first
    #[test]
    fn a_write_spooled_after_the_clock_stepped_back_lands_after_the_older_ones() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path().to_path_buf());
        let ahead = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .saturating_add(Duration::from_hours(1));
        spool
            .store_write_at(&stamp_at(ahead), "w1", &one_write("w1"))
            .unwrap();
        spool.store_write("w2", &one_write("w2")).unwrap();
        spool.store_write("w3", &one_write("w3")).unwrap();

        let name = |write: &SpooledWrite| write.body["name"].as_str().unwrap().to_string();
        let sent = RefCell::new(Vec::new());
        let stats = spool.flush_writes(&|write| {
            sent.borrow_mut().push(name(write));
            Ok("{}".to_string())
        });
        assert_eq!(stats.sent, 3);
        assert_eq!(*sent.borrow(), ["w1", "w2", "w3"]);
    }

    #[test]
    fn three_writes_behind_a_proxy_404_land_once_and_in_order_when_brain_returns() {
        let dir = tempfile::tempdir().unwrap();
        let spool = three_spooled(dir.path());
        let up = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&up);
        let server = serve(move |_| {
            if flag.load(Ordering::SeqCst) {
                brain(200, "{}")
            } else {
                proxy(404, "", "404 page not found")
            }
        });
        let agent = super::super::collect_agent();
        let flush = || spool.flush_writes(&|write| send(&agent, &server.base, "t", write));

        // Two minutes of the 1, 2, 4 ... 60 s backoff is about 8 flushes, the loop sends more
        for _ in 0..MAX_FAILS * 3 {
            let stats = flush();
            assert_eq!((stats.failed, stats.rejected), (1, 0));
        }
        assert_eq!(spool.status().rejected, 0);

        up.store(true, Ordering::SeqCst);
        assert_eq!(flush().sent, 3);
        assert!(!spool.has_writes());
        assert_eq!(spool.status().rejected, 0);
        let seen = server.seen.lock().unwrap();
        let landed: Vec<&String> = seen.iter().rev().take(3).rev().collect();
        for (n, body) in landed.iter().enumerate() {
            assert!(body.contains(&format!("\"w{}\"", n + 1)), "{landed:?}");
        }
    }

    #[test]
    fn a_404_from_brain_with_its_json_body_is_still_refused() {
        let dir = tempfile::tempdir().unwrap();
        let spool = three_spooled(dir.path());
        let server = serve(|_| brain(404, r#"{"error":"not found"}"#));
        let agent = super::super::collect_agent();

        let stats = spool.flush_writes(&|write| send(&agent, &server.base, "t", write));
        assert_eq!((stats.rejected, stats.sent), (3, 0));
        assert!(!spool.has_writes());
    }

    fn one_write(name: &str) -> SpooledWrite {
        SpooledWrite {
            path: "api/remember".into(),
            protocol: None,
            body: json!({ "name": name }),
        }
    }

    #[test]
    fn a_direct_write_never_passes_a_spooled_one() {
        let dir = tempfile::tempdir().unwrap();
        let spool = three_spooled(dir.path());
        let server = serve(|_| brain(200, "{}"));
        let agent = super::super::collect_agent();
        let send = |write: &SpooledWrite| send(&agent, &server.base, "t", write);

        let rx = RefCell::new(None);
        let direct = |write: &SpooledWrite| {
            assert_eq!(
                server.seen.lock().unwrap().len(),
                3,
                "spooled writes go first"
            );
            // A flush in another process waits until the direct write is done
            let other = Spool::new(dir.path().to_path_buf());
            let (tx, waiting) = mpsc::channel();
            thread::spawn(move || tx.send(other.lock_writes().is_ok()));
            assert!(waiting.recv_timeout(Duration::from_millis(300)).is_err());
            rx.replace(Some(waiting));
            send(write)
        };
        let through = spool
            .write_through(&send, &direct, "w4", &one_write("w4"))
            .unwrap();
        assert_eq!(through, Through::Sent("{}".into()));
        assert!(!spool.has_writes());
        let waiting = rx.take().unwrap();
        assert_eq!(waiting.recv_timeout(Duration::from_secs(5)), Ok(true));
        assert!(server.seen.lock().unwrap()[3].contains("\"w4\""));
    }

    #[test]
    fn a_write_spooled_during_the_flush_lands_after_the_direct_write() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path().to_path_buf());
        spool.store_write("w0", &one_write("w0")).unwrap();
        let sent = RefCell::new(Vec::new());
        let name = |write: &SpooledWrite| write.body["name"].as_str().unwrap().to_string();
        let send = |write: &SpooledWrite| {
            sent.borrow_mut().push(name(write));
            // Another process spools w2 while this flush runs, after this call took its stamp
            if sent.borrow().len() == 1 {
                Spool::new(dir.path().to_path_buf())
                    .store_write("w2", &one_write("w2"))
                    .unwrap();
            }
            Ok("{}".to_string())
        };
        let direct = |write: &SpooledWrite| {
            sent.borrow_mut().push(name(write));
            Ok("{}".to_string())
        };

        let through = spool
            .write_through(&send, &direct, "w1", &one_write("w1"))
            .unwrap();
        assert_eq!(through, Through::Sent("{}".into()));
        assert_eq!(*sent.borrow(), ["w0", "w1"]);
        let files = spool.write_files();
        assert_eq!(files.len(), 1);
        assert!(fs::read_to_string(&files[0]).unwrap().contains("\"w2\""));
    }

    #[test]
    fn write_through_spools_the_write_while_the_spool_still_holds_writes() {
        let dir = tempfile::tempdir().unwrap();
        let spool = three_spooled(dir.path());
        let server = serve(|_| proxy(404, "", "404 page not found"));
        let agent = super::super::collect_agent();
        let send = |write: &SpooledWrite| send(&agent, &server.base, "t", write);

        let through = spool
            .write_through(
                &send,
                &|_| panic!("no direct write"),
                "w4",
                &one_write("w4"),
            )
            .unwrap();
        assert_eq!(through, Through::Spooled);
        assert_eq!(spool.status().writes, 4);
        assert!(
            fs::read_to_string(spool.write_files()[3].clone())
                .unwrap()
                .contains("\"w4\"")
        );
    }

    #[test]
    fn a_direct_5xx_spools_the_write_and_keeps_its_place_before_a_busy_one() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path().to_path_buf());
        let direct = |write: &SpooledWrite| {
            // Another process meets the held lock, and spools after this write took its stamp
            let other = Spool::new(dir.path().to_path_buf());
            let through = other
                .write_through(
                    &|_| panic!("no flush"),
                    &|_| panic!("no send"),
                    "w2",
                    &one_write("w2"),
                )
                .unwrap();
            assert_eq!(through, Through::Busy);
            let _ = write;
            Err(ServerStatus {
                code: 500,
                body: r#"{"error":"boom"}"#.into(),
            }
            .into())
        };

        let through = spool
            .write_through(&|_| panic!("empty spool"), &direct, "w1", &one_write("w1"))
            .unwrap();
        assert_eq!(through, Through::Spooled);
        let files = spool.write_files();
        assert_eq!(files.len(), 2);
        assert!(fs::read_to_string(&files[0]).unwrap().contains("\"w1\""));
        assert!(fs::read_to_string(&files[1]).unwrap().contains("\"w2\""));
    }

    #[test]
    fn a_direct_write_brain_does_not_answer_is_spooled_under_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path().to_path_buf());
        let server = serve(|_| proxy(200, "", "<html>Sign in</html>"));
        let agent = super::super::collect_agent();
        let send = |write: &SpooledWrite| send(&agent, &server.base, "t", write);
        let held = Cell::new(false);
        let direct = |write: &SpooledWrite| {
            held.set(
                Spool::new(dir.path().to_path_buf())
                    .try_lock_writes()
                    .unwrap()
                    .is_none(),
            );
            send(write)
        };

        let through = spool
            .write_through(&send, &direct, "w1", &one_write("w1"))
            .unwrap();
        assert_eq!(through, Through::Spooled);
        assert!(held.get(), "the direct write runs under the lock");
        assert_eq!(spool.status().writes, 1);
    }

    #[test]
    fn a_held_spool_lock_spools_the_write_without_waiting() {
        struct Release(Sender<()>);
        impl Drop for Release {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path().to_path_buf());
        let (locked, is_locked) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let _release = Release(release);
        let holder = Spool::new(dir.path().to_path_buf());
        thread::spawn(move || {
            let _lock = holder.lock_writes().unwrap();
            let _ = locked.send(());
            let _ = released.recv_timeout(BLOCKED);
        });
        is_locked.recv_timeout(NO_WAIT).unwrap();

        let started = Instant::now();
        let through = spool
            .write_through(
                &|_| panic!("no flush"),
                &|_| panic!("no direct write"),
                "w1",
                &one_write("w1"),
            )
            .unwrap();
        assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
        assert_eq!(through, Through::Busy);
        assert_eq!(spool.status().writes, 1);
    }

    /// The answers that are not brain's: each must keep every spooled write
    fn not_brain(case: &str, request: &str) -> Reply {
        let get = request.starts_with("GET ");
        match case {
            "html" => proxy(200, "", "<html><form>Sign in</form></html>"),
            "empty" => proxy(200, "", ""),
            "login" if get => proxy(200, "", "<html><form>Sign in</form></html>"),
            // A redirect followed as a GET lands on brain's 405 for the POST route
            "to-brain" if get => brain(405, r#"{"error":"method not allowed"}"#),
            "login" | "to-brain" => proxy(302, "Location: /elsewhere\r\n", ""),
            "json-404" => proxy(404, "", r#"{"error":"not found"}"#),
            _ => unreachable!(),
        }
    }

    /// brain's 2xx for a write sent to `path`
    fn reply_ok(path: &str) -> Reply {
        if path == "mcp" {
            brain(
                200,
                r#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"{}"}],"isError":false}}"#,
            )
        } else {
            brain(200, "{}")
        }
    }

    #[test]
    fn writes_behind_an_answer_that_is_not_brains_wait_and_land_once_in_order() {
        for case in ["html", "empty", "login", "to-brain", "json-404"] {
            for mcp in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let spool = Spool::new(dir.path().to_path_buf());
                for n in 1..=3 {
                    let write = if mcp {
                        SpooledWrite {
                            path: "mcp".into(),
                            protocol: None,
                            body: json!({
                                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                "params": { "name": "remember", "arguments": { "name": format!("w{n}") } }
                            }),
                        }
                    } else {
                        one_write(&format!("w{n}"))
                    };
                    spool.store_write(&format!("w{n}"), &write).unwrap();
                }
                let up = Arc::new(AtomicBool::new(false));
                let flag = Arc::clone(&up);
                let server = serve_requests(move |line, _| {
                    if flag.load(Ordering::SeqCst) {
                        reply_ok(if mcp { "mcp" } else { "api" })
                    } else {
                        not_brain(case, line)
                    }
                });
                let agent = super::super::collect_agent();
                let send = |write: &SpooledWrite| send(&agent, &server.base, "t", write);

                for _ in 0..MAX_FAILS * 2 {
                    let stats = spool.flush_writes(&send);
                    assert_eq!(
                        (stats.sent, stats.failed, stats.rejected),
                        (0, 1, 0),
                        "{case} mcp={mcp}"
                    );
                }
                let through = spool
                    .write_through(&send, &send, "w4", &one_write("w4"))
                    .unwrap();
                assert_eq!(through, Through::Spooled, "{case} mcp={mcp}");
                assert_eq!(spool.status().writes, 4, "{case} mcp={mcp}");
                assert_eq!(spool.status().rejected, 0, "{case} mcp={mcp}");

                up.store(true, Ordering::SeqCst);
                server.seen.lock().unwrap().clear();
                assert_eq!(spool.flush_writes(&send).sent, 4, "{case} mcp={mcp}");
                assert!(!spool.has_writes());
                let seen = server.seen.lock().unwrap();
                assert_eq!(seen.len(), 4, "{case} mcp={mcp}: {seen:?}");
                for (n, body) in seen.iter().enumerate() {
                    assert!(
                        body.contains(&format!("\"w{}\"", n + 1)),
                        "{case}: {seen:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn only_a_refused_connection_marks_brain_down() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool_with_write(dir.path());
        let refused = |_: &SpooledWrite| -> Result<String> {
            Err(NoConnection("connection refused".into()).into())
        };
        for _ in 0..MAX_FAILS * 2 {
            let stats = spool.flush_writes(&refused);
            assert!(stats.down);
            assert_eq!(stats.rejected, 0);
        }

        assert!(spool.has_writes());
    }

    #[test]
    fn an_sse_body_and_a_json_body_both_parse() {
        let json_body = messages("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}").unwrap();
        assert_eq!(json_body.len(), 1);
        assert_eq!(json_body[0]["id"], json!(1));

        let sse =
            messages("event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}\n\n")
                .unwrap();
        assert_eq!(sse.len(), 1);
        assert_eq!(sse[0]["id"], json!(2));

        assert_eq!(messages("").unwrap(), Vec::<serde_json::Value>::new());
        assert!(messages("<html>no</html>").is_err());
    }
}
