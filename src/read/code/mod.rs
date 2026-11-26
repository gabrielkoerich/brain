//! The code index: definitions and references of every repo an agent works in, keyed by git blob

mod git;
mod ingest;
mod map;
mod start;
pub mod tags;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, fs, process};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;

use self::ingest::{ingest, prune, save_view, skip_reason};
pub use self::map::{BUDGET_DEFAULT, REFS_DEFAULT, TOOLS, tool_list};
pub use self::start::{StartMap, start_map};
use self::tags::Lang;
use crate::{read::hook, store::sqlite};

/// What `BRAIN_CODE_MAP` turns on: `off`, `tools` (the `code_*` tools without the session map) or
/// `on`, the default. The code map eval (`eval/codemap`) runs one arm per value
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    Tools,
    On,
}

impl Mode {
    pub fn from_env() -> Self {
        Self::parse(env::var("BRAIN_CODE_MAP").ok().as_deref())
    }

    fn parse(value: Option<&str>) -> Self {
        match value
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("off" | "0" | "false" | "no") => Self::Off,
            Some("tools") => Self::Tools,
            _ => Self::On,
        }
    }

    /// The `code_*` tools are listed and answered
    pub fn tools(self) -> bool {
        self != Self::Off
    }

    /// A session starts with the map
    pub fn map(self) -> bool {
        self == Self::On
    }
}

/// Whether a snapshot parses new blobs while its caller waits. A session start never does, the code
/// tools do so their answer is complete
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Inline {
    Parse,
    Never,
}

/// Version 2 adds Rust type references and `ranks`, so a version 1 index parses every blob again
const SCHEMA_VERSION: i64 = 2;
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS blobs (
    oid TEXT PRIMARY KEY,
    lang TEXT NOT NULL,
    skipped TEXT
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS blob_tags (
    blob_oid TEXT NOT NULL,
    lang TEXT NOT NULL,
    role TEXT NOT NULL,
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    line INTEGER NOT NULL,
    end_line INTEGER NOT NULL,
    sig TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS blob_tags_blob ON blob_tags(blob_oid);
CREATE INDEX IF NOT EXISTS blob_tags_name ON blob_tags(name);
CREATE TABLE IF NOT EXISTS views (
    worktree TEXT NOT NULL,
    repo TEXT NOT NULL,
    head TEXT NOT NULL,
    index_mtime INTEGER NOT NULL,
    tracked TEXT NOT NULL,
    files TEXT NOT NULL,
    used_at INTEGER NOT NULL,
    PRIMARY KEY (worktree, head, index_mtime)
);
CREATE TABLE IF NOT EXISTS ranks (
    files TEXT PRIMARY KEY,
    worktree TEXT NOT NULL,
    ranks TEXT NOT NULL,
    used_at INTEGER NOT NULL
) WITHOUT ROWID;
";

/// A file over this size is skipped, since it is data or generated code, not something to map
const MAX_BYTES: usize = 1 << 20;
/// A file with one of these markers near its top says it is generated
const GENERATED: [&str; 2] = ["@generated", "DO NOT EDIT"];
const MARKER_BYTES: usize = 2048;
/// The line starts of a comment in the languages the index reads
const COMMENTS: [&str; 4] = ["//", "#", "/*", "*"];
/// Directories of code the repo carries but does not own
const SKIP_DIRS: [&str; 4] = ["vendor", "third_party", "node_modules", "site-packages"];
/// Directories of build output and environments, skipped only when untracked, since a repo may own a `build/`
const OUTPUT_DIRS: [&str; 6] = [".venv", "venv", "env", "target", "dist", "build"];
/// A query reads and hashes at most this many untracked files, and counts the rest as pending
const UNTRACKED_MAX: usize = 2000;
/// A query holds at most this many bytes of untracked text, and counts the rest as pending
const UNTRACKED_BYTES: usize = 64 << 20;
/// A queue file names one path, so a bigger one is not a queue file and is never read
const QUEUE_FILE_MAX: u64 = 4096;
/// Views kept per worktree. Older ones go, and the indexer deletes the blobs no kept view names
const VIEWS_KEPT: i64 = 3;
/// Blobs read and parsed per transaction, so a reader sees progress and a big repo commits in steps
const BATCH: usize = 256;
/// A batch is read from git in groups of at most this many bytes, so a batch never holds 256 big blobs at once
const READ_MAX: usize = 32 << 20;
/// A query parses this many new blobs itself. More go to a background `brain code index`
const INLINE_MAX: usize = 64;
/// Each git call of a query must end within this
const QUERY_GIT: Duration = Duration::from_secs(10);
/// Each git call of the indexer must end within this
const INDEX_GIT: Duration = Duration::from_secs(120);
/// How long `brain code index` waits for the lock. The bridge waits for none, its repo is queued
pub const INDEX_WAIT: Duration = Duration::from_secs(600);

/// The code index in one SQLite file. `exe` runs the background indexer, None runs nothing
pub struct CodeIndex {
    db: PathBuf,
    exe: Option<PathBuf>,
    /// Each git call of the indexer must end within this, counted from when it holds the lock
    git_wait: Duration,
    /// Batches one index run parses before it stops, so a test can stop it midway
    batches: usize,
    /// Rankings by view and focus, so a bridge ranks a view once
    ranks: Mutex<Vec<(String, Arc<map::Ranked>)>>,
    /// File graphs by view, so `code_related` and a ranking walk one in memory instead of joining tags
    graphs: Mutex<Vec<(String, Arc<map::FileGraph>)>>,
    #[cfg(test)]
    started: Mutex<Vec<Vec<String>>>,
    /// Runs once, after a queue entry is renamed to `.run` and before its worktree is indexed
    #[cfg(test)]
    mid_pass: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// What one index run or query did
#[derive(Debug, Default, Clone, Serialize)]
pub struct Stats {
    /// Indexable files in the worktree's view
    pub files: usize,
    /// Blobs read and parsed by this run. A blob another view already has is not parsed again
    pub parsed: usize,
    /// New blobs left to a background indexer and untracked files past the cap, so the answer can
    /// miss their tags
    pub pending: usize,
    /// Bytes of blob content read from git
    pub bytes: usize,
    /// Another indexer held the lock, so it indexes this worktree from the queue
    pub queued: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Hit {
    pub path: String,
    pub role: String,
    pub kind: String,
    pub name: String,
    pub line: u32,
    pub end_line: u32,
    pub sig: String,
}

#[derive(Debug, Serialize)]
pub struct Found {
    pub worktree: PathBuf,
    pub hits: Vec<Hit>,
    #[serde(flatten)]
    pub stats: Stats,
}

/// A worktree at one moment: the indexable files as path to blob oid
struct View {
    worktree: PathBuf,
    repo: PathBuf,
    head: String,
    index_mtime: i64,
    /// The files as the git index has them, before the edits in the worktree
    tracked: BTreeMap<String, String>,
    files: BTreeMap<String, String>,
    /// The contents of edited and untracked files by oid, read once so the oid matches the text
    dirty: HashMap<String, Vec<u8>>,
    /// Untracked files past `UNTRACKED_MAX`, left unread
    unread: usize,
}

struct Stored {
    tracked: BTreeMap<String, String>,
    files: BTreeMap<String, String>,
}

/**
 * The temp tables of a snapshot: the view's files, the module name each file stands for, tags
 * parsed in memory, and files and tags joined as `vt`
 **/
const SNAPSHOT: &str = "
CREATE TEMP TABLE IF NOT EXISTS vf (path TEXT PRIMARY KEY, oid TEXT NOT NULL) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS temp.vf_oid ON vf(oid);
CREATE TEMP TABLE IF NOT EXISTS vm (path TEXT NOT NULL, name TEXT NOT NULL);
CREATE TEMP TABLE IF NOT EXISTS xt (
    blob_oid TEXT NOT NULL,
    role TEXT NOT NULL,
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    line INTEGER NOT NULL,
    end_line INTEGER NOT NULL,
    sig TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS temp.xt_name ON xt(name);
DELETE FROM temp.vf;
DELETE FROM temp.vm;
DELETE FROM temp.xt;
CREATE TEMP VIEW IF NOT EXISTS vt AS
    SELECT f.path, t.role, t.kind, t.name, t.line, t.end_line, t.sig
    FROM temp.vf AS f JOIN main.blob_tags AS t ON t.blob_oid = f.oid
    UNION ALL
    SELECT f.path, x.role, x.kind, x.name, x.line, x.end_line, x.sig
    FROM temp.vf AS f JOIN temp.xt AS x ON x.blob_oid = f.oid;
";

/// A worktree as one query sees it, see `CodeIndex::snapshot`
pub(crate) struct Snapshot {
    pub(crate) conn: Connection,
    view: View,
    pub(crate) stats: Stats,
    /// The focus files the query named, relative to the worktree
    pub(crate) focus: Vec<String>,
    /// Files whose tags the answer has
    ready: usize,
    /// HEAD of the stored view that answered because git could not list the files in time
    stale: Option<String>,
    /// A hash of the file list, the key of its stored ranking
    key: String,
    /// The connection is the indexer's, which holds the writer lock
    writable: bool,
}

impl Snapshot {
    /**
     * Fills the temp tables from the view, and with `Inline::Parse` parses in memory the focus and
     * edited files among `left`, the new blobs a background indexer has not reached
     **/
    fn fill(&mut self, left: &[(String, String)], inline: Inline, deadline: Instant) -> Result<()> {
        self.conn.execute_batch(SNAPSHOT)?;
        {
            let mut file = self
                .conn
                .prepare("INSERT INTO temp.vf (path, oid) VALUES (?1, ?2)")?;
            let mut module = self
                .conn
                .prepare("INSERT INTO temp.vm (path, name) VALUES (?1, ?2)")?;
            for (path, oid) in &self.view.files {
                file.execute(params![path, oid])?;
                if let Some(name) = module_name(path) {
                    module.execute(params![path, name])?;
                }
            }
        }
        let extra = match inline {
            Inline::Parse => parse_first(&self.conn, &self.view, left, &self.focus, deadline)?,
            Inline::Never => HashSet::new(),
        };
        let unready: HashSet<&str> = left
            .iter()
            .map(|(oid, _)| oid.as_str())
            .filter(|oid| !extra.contains(*oid))
            .collect();
        self.ready = self
            .view
            .files
            .values()
            .filter(|oid| !unready.contains(oid.as_str()))
            .count();
        self.key = sha1_smol::Sha1::from(serde_json::to_string(&self.view.files)?)
            .digest()
            .to_string();
        Ok(())
    }

    /// Every file has its tags and the view is current, so a ranking of it can be stored
    pub(crate) fn complete(&self) -> bool {
        self.stale.is_none() && self.ready == self.view.files.len()
    }

    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    pub(crate) fn writable(&self) -> bool {
        self.writable
    }

    pub(crate) fn worktree(&self) -> &Path {
        &self.view.worktree
    }

    pub(crate) fn files(&self) -> &BTreeMap<String, String> {
        &self.view.files
    }

    pub(crate) fn ready(&self) -> usize {
        self.ready
    }

    /// The paths of edited and untracked files
    pub(crate) fn dirty(&self) -> Vec<&str> {
        self.view
            .files
            .iter()
            .filter(|(_, oid)| self.view.dirty.contains_key(*oid))
            .map(|(path, _)| path.as_str())
            .collect()
    }

    /// The text of a file as the view has it
    pub(crate) fn text(&self, path: &str) -> Option<Vec<u8>> {
        let oid = self.view.files.get(path)?;
        if let Some(content) = self.view.dirty.get(oid) {
            return Some(content.clone());
        }

        fs::read(self.view.worktree.join(path)).ok()
    }

    /// The line every answer ends with
    pub(crate) fn status(&self) -> String {
        if let Some(head) = &self.stale {
            let short = if head.is_empty() {
                "no commit"
            } else {
                &head[..head.len().min(12)]
            };
            return format!("index: stale since {short}");
        }

        if self.ready < self.view.files.len() {
            return format!(
                "index: partial {}/{} files",
                self.ready,
                self.view.files.len()
            );
        }

        "index: complete".to_string()
    }
}

impl CodeIndex {
    /// `code.db` in brain's state folder, with this binary as the background indexer
    pub fn local() -> Result<Self> {
        let state = hook::state_dir().context("no state folder, HOME is not set")?;
        Ok(Self {
            db: state.join("code.db"),
            exe: hook::brain_exe(),
            git_wait: INDEX_GIT,
            batches: usize::MAX,
            ranks: Mutex::default(),
            graphs: Mutex::default(),
            #[cfg(test)]
            started: Mutex::default(),
            #[cfg(test)]
            mid_pass: Mutex::default(),
        })
    }

    pub fn at(db: &Path) -> Self {
        Self {
            db: db.to_path_buf(),
            exe: None,
            git_wait: INDEX_GIT,
            batches: usize::MAX,
            ranks: Mutex::default(),
            graphs: Mutex::default(),
            #[cfg(test)]
            started: Mutex::default(),
            #[cfg(test)]
            mid_pass: Mutex::default(),
        }
    }

    /**
     * Brings the view of the worktree that holds `dir` up to date, parsing only blobs no view has
     * yet. The worktree goes in the queue first. When another indexer still holds the lock after
     * `wait`, that one indexes it and this returns `queued`. The holder works the whole queue, so
     * one indexer per machine serves every repo
     **/
    pub fn index(&self, dir: &Path, wait: Duration) -> Result<Stats> {
        let (top, _) = git::discover(dir, Instant::now() + QUERY_GIT)
            .with_context(|| format!("{} is not in a git work tree", dir.display()))?;
        self.enqueue(&top)?;
        let Some(lock) = self.lock(wait)? else {
            return Ok(Stats {
                queued: true,
                ..Stats::default()
            });
        };
        let conn = open_writer(&self.db)?;
        let (mine, _) = self.index_queued(
            &conn,
            &Entry {
                path: self.queue_dir().join(entry_name(&top)),
                top: top.clone(),
            },
        );
        self.drain(&conn, lock)?;
        mine
    }

    /**
     * Indexes every queued worktree, then prunes. A request that lands while the lock is let go
     * finds no holder, so the queue is read again after the lock is free and taken back if needed.
     * An entry whose file could not be removed would loop, so the loop ends when only those are left
     **/
    fn drain(&self, conn: &Connection, mut lock: fs::File) -> Result<()> {
        let mut stuck = BTreeSet::new();
        loop {
            let started = self.queued()?;
            for entry in &started {
                let (result, removed) = self.index_queued(conn, entry);
                if let Err(err) = result {
                    eprintln!("brain: code index {}: {err:#}", entry.top.display());
                }
                if !removed {
                    stuck.insert(entry.clone());
                }
            }
            prune(conn)?;
            drop(lock);
            let left = self.queued()?;
            if left.iter().all(|entry| stuck.contains(entry)) {
                return Ok(());
            }

            match self.lock(Duration::ZERO)? {
                Some(next) => lock = next,
                None => return Ok(()),
            }
        }
    }

    /// Indexes one worktree and takes it off the queue. Its entry is renamed while it runs, so a
    /// request that comes in meanwhile stays queued, and a run that dies leaves it for the next.
    /// The flag says whether the running file is gone
    fn index_queued(&self, conn: &Connection, entry: &Entry) -> (Result<Stats>, bool) {
        let mut running = entry.path.clone();
        if running.extension().is_none_or(|ext| ext != "run") {
            let mut renamed = entry.path.as_os_str().to_owned();
            renamed.push(".run");
            if fs::rename(&entry.path, &renamed).is_ok() {
                running = renamed.into();
            }
        }
        #[cfg(test)]
        if let Some(hook) = self.mid_pass.lock().expect("mid_pass").take() {
            hook();
        }
        let stats = self.index_one(conn, &entry.top);
        let removed = fs::remove_file(&running).is_ok() || !running.exists();
        (stats, removed)
    }

    fn index_one(&self, conn: &Connection, top: &Path) -> Result<Stats> {
        let deadline = Instant::now() + self.git_wait;
        let (top, repo) = git::discover(top, deadline)
            .with_context(|| format!("{} is not in a git work tree", top.display()))?;
        let view = view_of(
            Some(conn),
            &top,
            &repo,
            Untracked {
                files: UNTRACKED_MAX,
                bytes: UNTRACKED_BYTES,
            },
            deadline,
        )?;
        // The view goes in first, so a run that dies midway leaves its parsed blobs named
        save_view(conn, &view)?;
        let (parsed, bytes) = ingest(conn, &view, || Instant::now() + self.git_wait, self.batches)?;
        let stats = Stats {
            files: view.files.len(),
            pending: view.unread,
            parsed,
            bytes,
            ..Stats::default()
        };
        // The indexer ranks the view once, so a query on it never pays for the ranking
        let mut snap = Snapshot {
            conn: open_writer(&self.db)?,
            view,
            stats,
            focus: Vec::new(),
            ready: 0,
            stale: None,
            key: String::new(),
            writable: true,
        };
        snap.fill(&[], Inline::Parse, Instant::now() + self.git_wait)?;
        self.file_ranks(&snap)?;
        Ok(snap.stats)
    }

    /**
     * Every definition and reference named `name` in the worktree that holds `dir`, as the files are
     * now. A few new or edited files are parsed first. Many go to a background indexer, and the
     * answer counts them as pending. The query never waits for another indexer, and it only writes
     * the rows of its own worktree
     **/
    pub fn find(&self, dir: &Path, name: &str) -> Result<Found> {
        let snap = self.snapshot(dir, &[], Inline::Parse)?;
        let hits = hits(&snap.conn, name)?;
        Ok(Found {
            worktree: snap.view.worktree,
            hits,
            stats: snap.stats,
        })
    }

    /**
     * The worktree that holds `dir` as a query sees it: `temp.vt` on the snapshot's connection holds
     * the tags of every ready file. Up to `INLINE_MAX` new blobs are parsed into `code.db` when the
     * lock is free. Otherwise a background indexer takes them, and the focus and edited files among
     * them are parsed in memory, so the answer includes them. `Inline::Never` parses and writes
     * nothing: the new blobs all go to the background indexer and the answer has the ready files.
     * When git cannot list the files in time, the newest stored view answers and the snapshot is
     * stale. It only writes the rows of its own worktree
     **/
    pub(crate) fn snapshot(
        &self,
        dir: &Path,
        focus: &[String],
        inline: Inline,
    ) -> Result<Snapshot> {
        let deadline = Instant::now() + QUERY_GIT;
        let (top, repo) = git::discover(dir, deadline)
            .with_context(|| format!("{} is not in a git work tree", dir.display()))?;
        let focus: Vec<String> = focus.iter().map(|path| relative(&top, path)).collect();
        let reader = open_reader(&self.db)?;
        let cap = Untracked {
            files: UNTRACKED_MAX,
            bytes: UNTRACKED_BYTES,
        };
        let (view, stale) = match view_of(reader.as_ref(), &top, &repo, cap, deadline) {
            Ok(view) => (view, None),
            Err(err) => match reader.as_ref().map(|conn| newest(conn, &top)).transpose()? {
                Some(Some(view)) => {
                    let head = view.head.clone();
                    (view, Some(head))
                }
                _ => return Err(err),
            },
        };
        let mut stats = Stats {
            files: view.files.len(),
            pending: view.unread,
            ..Stats::default()
        };
        let mut writer = None;
        let mut left: Vec<(String, String)> = Vec::new();
        if stale.is_none() {
            let missing: Vec<(String, String)> = match &reader {
                Some(conn) => missing(conn, &view)?,
                None => unique_oids(&view)
                    .into_iter()
                    .map(|(oid, path)| (oid.to_string(), path.to_string()))
                    .collect(),
            };
            let fresh = match &reader {
                Some(conn) => stored(conn, &view)?.is_some_and(|stored| stored.files == view.files),
                None => false,
            };
            if !missing.is_empty() || !fresh {
                let lock = if inline == Inline::Parse && missing.len() <= INLINE_MAX {
                    self.lock(Duration::ZERO)?
                } else {
                    None
                };
                if let Some(lock) = lock {
                    let conn = open_writer(&self.db)?;
                    save_view(&conn, &view)?;
                    (stats.parsed, stats.bytes) = ingest(&conn, &view, || deadline, self.batches)?;
                    drop(lock);
                    // An indexer that found this query's lock busy left its worktree queued with no holder
                    self.kick();
                    writer = Some(conn);
                } else if !missing.is_empty() || inline == Inline::Never {
                    // A busy lock means an indexer runs, so this one gives up at once instead of queuing
                    stats.pending += missing.len();
                    self.index_later(&top, Duration::ZERO);
                    left = missing;
                }
            }
        }

        let conn = match (writer, reader) {
            (Some(conn), _) | (None, Some(conn)) => conn,
            (None, None) => {
                let conn = Connection::open_in_memory()?;
                conn.execute_batch(SCHEMA)?;
                conn
            }
        };
        let mut snap = Snapshot {
            conn,
            view,
            stats,
            focus,
            ready: 0,
            stale,
            key: String::new(),
            writable: false,
        };
        snap.fill(&left, inline, deadline)?;
        Ok(snap)
    }

    /// Starts an indexer for the queue when it is not empty
    fn kick(&self) {
        if let Ok(queued) = self.queued()
            && let Some(entry) = queued.first()
        {
            self.index_later(&entry.top, Duration::ZERO);
        }
    }

    fn queue_dir(&self) -> PathBuf {
        self.db.with_extension("queue")
    }

    /// Adds `top` to the queue the lock holder works, one file per worktree, so a repeat is a no-op
    fn enqueue(&self, top: &Path) -> Result<()> {
        let dir = self.queue_dir();
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let name = entry_name(top);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |age| age.subsec_nanos());
        let tmp = dir.join(format!("{name}.{}.{nanos}.tmp", process::id()));
        fs::write(&tmp, top.as_os_str().as_bytes())
            .with_context(|| format!("write {}", tmp.display()))?;
        fs::rename(&tmp, dir.join(&name)).with_context(|| format!("queue {}", top.display()))
    }

    /// The queue entries, also those a dead indexer left running. A file that does not name a
    /// worktree is removed here, so no caller loops on it
    fn queued(&self) -> Result<Vec<Entry>> {
        let dir = self.queue_dir();
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err).with_context(|| format!("read {}", dir.display())),
        };
        let mut found = BTreeSet::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "tmp") {
                continue;
            }

            if fs::metadata(&path).is_ok_and(|meta| meta.len() > QUEUE_FILE_MAX) {
                continue;
            }

            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let top = PathBuf::from(OsStr::from_bytes(&bytes));
            if top.is_absolute() && top.join(".git").exists() {
                found.insert(Entry { path, top });
            } else {
                eprintln!(
                    "brain: code queue: removed {}, it names no worktree",
                    path.display()
                );
                let _ = fs::remove_file(&path);
            }
        }
        Ok(found.into_iter().collect())
    }

    /// Starts a detached `brain code index` for `dir` that waits up to `wait` for the lock
    pub fn index_later(&self, dir: &Path, wait: Duration) {
        let args = vec![
            "code".to_string(),
            "index".into(),
            "--wait".into(),
            wait.as_secs().to_string(),
            dir.display().to_string(),
        ];
        #[cfg(test)]
        self.started.lock().expect("started").push(args.clone());
        if let Some(exe) = &self.exe {
            hook::spawn_detached(exe, &args, self.db.parent());
        }
    }

    fn lock_path(&self) -> PathBuf {
        sqlite::lock_path(&self.db)
    }

    /// The writer lock, or None when another process still holds it after `wait`
    fn lock(&self, wait: Duration) -> Result<Option<fs::File>> {
        if let Some(parent) = self.db.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let path = self.lock_path();
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        let deadline = Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(file)),
                Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(fs::TryLockError::WouldBlock) => return Ok(None),
                Err(fs::TryLockError::Error(err)) => {
                    return Err(err).with_context(|| format!("lock {}", path.display()));
                }
            }
        }
    }
}

fn open_writer(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.query_row("PRAGMA journal_mode = WAL", [], |row| {
        row.get::<_, String>(0)
    })?;
    // code.db is a cache rebuilt from git, so it skips the fsync on each commit
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    let version = check_version(&conn, path)?;
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(SCHEMA)?;
    if version < SCHEMA_VERSION {
        tx.execute_batch("DELETE FROM blob_tags; DELETE FROM blobs;")?;
    }
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(conn)
}

/// A read-only connection, or None before the first index run made the file
fn open_reader(path: &Path) -> Result<Option<Connection>> {
    if !path.exists() {
        return Ok(None);
    }

    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    if check_version(&conn, path)? < SCHEMA_VERSION {
        return Ok(None);
    }

    Ok(Some(conn))
}

fn check_version(conn: &Connection, path: &Path) -> Result<i64> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        bail!(
            "{} is from a newer brain (schema {version}). Remove it, the code index rebuilds from git",
            path.display()
        );
    }

    Ok(version)
}

/// How much untracked text a view reads
#[derive(Debug, Clone, Copy)]
struct Untracked {
    files: usize,
    bytes: usize,
}

/// One queue file and the worktree it names
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Entry {
    path: PathBuf,
    top: PathBuf,
}

/// The queue file name of a worktree
fn entry_name(top: &Path) -> String {
    sha1_smol::Sha1::from(top.as_os_str().as_bytes())
        .digest()
        .to_string()
}

fn in_dirs(path: &str, dirs: &[&str]) -> bool {
    path.split('/').any(|part| dirs.contains(&part))
}

/// The language of a path the index takes, or None for a file it skips by its path alone
fn indexable(path: &str) -> Option<Lang> {
    if in_dirs(path, &SKIP_DIRS) {
        return None;
    }

    Lang::of(path)
}

/**
 * The current view of a worktree. HEAD and the index file's mtime decide whether the stored file
 * list still holds, so `git ls-files` runs only after a commit, checkout or add. `git status` runs
 * every time, and only the files it names are read and hashed, at most `untracked.files` new ones
 * and `untracked.bytes` of their text
 **/
fn view_of(
    conn: Option<&Connection>,
    top: &Path,
    repo: &Path,
    untracked: Untracked,
    deadline: Instant,
) -> Result<View> {
    let (head, index) = git::head_and_index(top, deadline)?;
    let index_mtime = fs::metadata(&index)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|age| i64::try_from(age.as_nanos()).ok())
        .unwrap_or(0);
    let mut view = View {
        worktree: top.to_path_buf(),
        repo: repo.to_path_buf(),
        head,
        index_mtime,
        tracked: BTreeMap::new(),
        files: BTreeMap::new(),
        dirty: HashMap::new(),
        unread: 0,
    };
    let known = match conn {
        Some(conn) => stored(conn, &view)?,
        None => None,
    };
    view.tracked = if let Some(stored) = known {
        stored.tracked
    } else {
        let listed: BTreeMap<String, String> = git::ls_files(top, deadline)?
            .into_iter()
            .filter(|(path, _)| indexable(path).is_some())
            .collect();
        let paths: Vec<&str> = listed.keys().map(String::as_str).collect();
        let vendored = git::vendored(top, &paths, deadline)?;
        listed
            .into_iter()
            .filter(|(path, _)| !vendored.contains(path))
            .collect()
    };
    view.files = view.tracked.clone();

    let format = if view
        .tracked
        .values()
        .next()
        .is_some_and(|oid| oid.len() == 64)
    {
        git::ObjectFormat::Sha256
    } else {
        git::ObjectFormat::Sha1
    };
    let changed: Vec<String> = git::changed(top, deadline)?
        .into_iter()
        .filter(|path| indexable(path).is_some())
        .filter(|path| view.tracked.contains_key(path) || !in_dirs(path, &OUTPUT_DIRS))
        .collect();
    let new: Vec<&str> = changed
        .iter()
        .filter(|path| !view.tracked.contains_key(*path))
        .map(String::as_str)
        .collect();
    let vendored = git::vendored(top, &new, deadline)?;
    let mut read_new = 0;
    let mut read_bytes = 0;
    for path in &changed {
        view.files.remove(path);
        if vendored.contains(path) {
            continue;
        }

        if !view.tracked.contains_key(path) {
            if read_new == untracked.files {
                view.unread += 1;
                continue;
            }

            read_new += 1;
        }

        let full = top.join(path);
        let Ok(meta) = fs::symlink_metadata(&full) else {
            continue;
        };
        if !meta.is_file() || meta.len() > u64::try_from(MAX_BYTES)? {
            continue;
        }

        if !view.tracked.contains_key(path) {
            let len = usize::try_from(meta.len())?;
            if read_bytes + len > untracked.bytes {
                view.unread += 1;
                continue;
            }

            read_bytes += len;
        }

        let Ok(content) = fs::read(&full) else {
            continue;
        };
        let oid = git::blob_oid(&content, format);
        view.files.insert(path.clone(), oid.clone());
        view.dirty.insert(oid, content);
    }
    Ok(view)
}

fn stored(conn: &Connection, view: &View) -> Result<Option<Stored>> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT tracked, files FROM views WHERE worktree = ?1 AND head = ?2 AND index_mtime = ?3",
            params![view.worktree.to_string_lossy(), view.head, view.index_mtime],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((tracked, files)) = row else {
        return Ok(None);
    };
    Ok(Some(Stored {
        tracked: serde_json::from_str(&tracked)?,
        files: serde_json::from_str(&files)?,
    }))
}

/// Each blob of the view once, with the first path that holds it
fn unique_oids(view: &View) -> BTreeMap<&str, &str> {
    let mut oids = BTreeMap::new();
    for (path, oid) in &view.files {
        oids.entry(oid.as_str()).or_insert(path.as_str());
    }
    oids
}

/// The blobs of the view no run has parsed yet, edited files first, as oid and path
fn missing(conn: &Connection, view: &View) -> Result<Vec<(String, String)>> {
    let mut known = conn.prepare_cached("SELECT 1 FROM blobs WHERE oid = ?1")?;
    let mut out = Vec::new();
    for (oid, path) in unique_oids(view) {
        if !known.exists([oid])? {
            out.push((oid.to_string(), path.to_string()));
        }
    }
    out.sort_by_key(|(oid, _)| !view.dirty.contains_key(oid));
    Ok(out)
}

/// Keeps the newest `VIEWS_KEPT` rankings of one worktree. It touches no other worktree
fn keep_ranks(conn: &Connection, worktree: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM ranks WHERE worktree = ?1 AND files NOT IN (
            SELECT files FROM ranks WHERE worktree = ?1 ORDER BY used_at DESC LIMIT ?2
        )",
        params![worktree, VIEWS_KEPT],
    )?;
    Ok(())
}

fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|age| i64::try_from(age.as_nanos()).ok())
        .unwrap_or(0)
}

fn hits(conn: &Connection, name: &str) -> Result<Vec<Hit>> {
    let mut stmt = conn.prepare_cached(
        "SELECT path, role, kind, name, line, end_line, sig FROM temp.vt
         WHERE name = ?1
         ORDER BY role, path, line",
    )?;
    let rows = stmt.query_map([name], |row| {
        Ok(Hit {
            path: row.get(0)?,
            role: row.get(1)?,
            kind: row.get(2)?,
            name: row.get(3)?,
            line: row.get(4)?,
            end_line: row.get(5)?,
            sig: row.get(6)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/**
 * The module a file stands for, which `db::open` or `import db` names: its stem, or its folder for
 * `mod.rs`, `__init__.py` and `index.ts`. A crate root names no module
 **/
fn module_name(path: &str) -> Option<&str> {
    let mut parts = path.rsplit('/');
    let file = parts.next()?;
    let stem = file.split_once('.').map_or(file, |(stem, _)| stem);
    let name = match stem {
        "mod" | "__init__" | "index" => parts.next()?,
        "lib" | "main" => return None,
        _ => stem,
    };
    (!name.is_empty()).then_some(name)
}

/// A path an agent gave, relative to the worktree, also when it is absolute or starts with `./`
fn relative(top: &Path, path: &str) -> String {
    let given = Path::new(path);
    let inside = given
        .strip_prefix(top)
        .ok()
        .map(Path::to_path_buf)
        .or_else(|| {
            let real = fs::canonicalize(given).ok()?;
            real.strip_prefix(top).ok().map(Path::to_path_buf)
        })
        .unwrap_or_else(|| given.to_path_buf());
    inside
        .to_string_lossy()
        .trim_start_matches("./")
        .to_string()
}

/// The view a worktree last stored, for a query whose git calls could not finish
fn newest(conn: &Connection, top: &Path) -> Result<Option<View>> {
    let row: Option<(String, String, i64, String, String)> = conn
        .query_row(
            "SELECT repo, head, index_mtime, tracked, files FROM views WHERE worktree = ?1
             ORDER BY used_at DESC LIMIT 1",
            [top.to_string_lossy()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let Some((repo, head, index_mtime, tracked, files)) = row else {
        return Ok(None);
    };
    Ok(Some(View {
        worktree: top.to_path_buf(),
        repo: PathBuf::from(repo),
        head,
        index_mtime,
        tracked: serde_json::from_str(&tracked)?,
        files: serde_json::from_str(&files)?,
        dirty: HashMap::new(),
        unread: 0,
    }))
}

/**
 * Parses in memory the blobs a background indexer has not reached that the answer must not miss:
 * the focus files, then the edited ones, up to `INLINE_MAX`. Their tags go to `temp.xt`, and the
 * oids parsed come back
 **/
fn parse_first(
    conn: &Connection,
    view: &View,
    left: &[(String, String)],
    focus: &[String],
    deadline: Instant,
) -> Result<HashSet<String>> {
    let focus_oids: HashSet<&str> = focus
        .iter()
        .filter_map(|path| view.files.get(path))
        .map(String::as_str)
        .collect();
    let mut first: Vec<&(String, String)> = left
        .iter()
        .filter(|(oid, _)| focus_oids.contains(oid.as_str()) || view.dirty.contains_key(oid))
        .collect();
    first.sort_by_key(|(oid, _)| !focus_oids.contains(oid.as_str()));
    first.truncate(INLINE_MAX);
    let clean: Vec<&str> = first
        .iter()
        .map(|(oid, _)| oid.as_str())
        .filter(|oid| !view.dirty.contains_key(*oid))
        .collect();
    let contents = git::cat_blobs(&view.worktree, &clean, deadline)?;
    let mut done = HashSet::new();
    let mut tag = conn.prepare(
        "INSERT INTO temp.xt (blob_oid, role, kind, name, line, end_line, sig) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    for (oid, path) in first {
        let Some(content) = view.dirty.get(oid).or_else(|| contents.get(oid)) else {
            continue;
        };
        let Some(lang) = indexable(path) else {
            continue;
        };
        done.insert(oid.clone());
        if skip_reason(content).is_some() {
            continue;
        }

        let Ok(tags) = tags::extract(lang, content) else {
            continue;
        };
        for found in tags {
            tag.execute(params![
                oid,
                found.role.name(),
                found.kind,
                found.name,
                found.line,
                found.end_line,
                found.sig
            ])?;
        }
    }
    Ok(done)
}

/// Queues the worktree of the current directory for the background indexer and returns at once
pub fn index_cwd_later() {
    let Ok(dir) = env::current_dir() else {
        return;
    };
    if let Ok(index) = CodeIndex::local() {
        index.index_later(&dir, Duration::ZERO);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::process::Command;
    use std::sync::{Arc, mpsc};

    use super::*;
    use crate::testing::{BLOCKED, NO_WAIT};

    #[test]
    fn the_code_map_mode_is_on_unless_turned_off() {
        assert_eq!(Mode::parse(None), Mode::On);
        assert_eq!(Mode::parse(Some("on")), Mode::On);
        assert_eq!(Mode::parse(Some(" OFF ")), Mode::Off);
        assert_eq!(Mode::parse(Some("0")), Mode::Off);
        assert_eq!(Mode::parse(Some("tools")), Mode::Tools);
        assert!(Mode::Tools.tools() && !Mode::Tools.map());
        assert!(!Mode::Off.tools());
    }

    #[test]
    fn a_code_db_writer_does_not_sync_each_commit() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open_writer(&dir.path().join("code.db")).unwrap();
        let sync: i64 = conn
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap();
        // 1 is NORMAL, the default 2 is FULL
        assert_eq!(sync, 1);
    }

    pub(super) fn run_git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    pub(super) fn write(dir: &Path, path: &str, text: &str) {
        let full = dir.join(path);
        fs::create_dir_all(full.parent().expect("parent")).expect("mkdir");
        fs::write(full, text).expect("write");
    }

    /// A committed repo with `n` Rust files, each defining `f<i>` that calls `shared`
    pub(super) fn repo(root: &Path, n: usize) -> PathBuf {
        let repo = root.join("repo");
        fs::create_dir_all(&repo).expect("mkdir");
        run_git(&repo, &["init", "-q"]);
        for i in 0..n {
            write(
                &repo,
                &format!("src/m{i}.rs"),
                &format!("pub fn f{i}() -> u32 {{\n    shared({i})\n}}\n"),
            );
        }
        write(
            &repo,
            "src/shared.rs",
            "pub fn shared(x: u32) -> u32 { x }\n",
        );
        write(&repo, "README.md", "# repo\n");
        run_git(&repo, &["add", "-A"]);
        run_git(&repo, &["commit", "-q", "-m", "first"]);
        repo
    }

    /// Every path under `dir` with its size and mtime, `.git` included
    fn snapshot(dir: &Path) -> BTreeMap<PathBuf, (u64, SystemTime)> {
        let mut out = BTreeMap::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).expect("read dir") {
                let entry = entry.expect("entry");
                let meta = entry.metadata().expect("meta");
                if meta.is_dir() {
                    stack.push(entry.path());
                }
                out.insert(entry.path(), (meta.len(), meta.modified().expect("mtime")));
            }
        }
        out
    }

    fn defs(found: &Found) -> Vec<(String, u32)> {
        found
            .hits
            .iter()
            .filter(|hit| hit.role == "def")
            .map(|hit| (hit.path.clone(), hit.line))
            .collect()
    }

    #[test]
    fn a_second_worktree_reuses_every_blob_and_is_ready_at_once() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = repo(root.path(), 200);
        let index = CodeIndex::at(&root.path().join("state/code.db"));

        let first = index.index(&repo, Duration::ZERO).expect("index");
        assert_eq!(first.files, 201, "every Rust file, and no README");
        assert_eq!(first.parsed, 201, "a new repo parses every file");

        let second = root.path().join("second");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                second.to_str().expect("utf-8"),
                "-b",
                "two",
            ],
        );
        let start = Instant::now();
        let stats = index.index(&second, Duration::ZERO).expect("index second");
        assert!(start.elapsed() < NO_WAIT, "took {:?}", start.elapsed());
        assert_eq!(stats.files, 201, "the same files");
        assert_eq!(stats.parsed, 0, "the second worktree shares every blob");

        let found = index.find(&second, "shared").expect("find");
        assert_eq!(
            defs(&found),
            vec![("src/shared.rs".to_string(), 1)],
            "definition"
        );
        assert_eq!(
            found.hits.iter().filter(|hit| hit.role == "ref").count(),
            200,
            "one call in each file"
        );
    }

    #[test]
    fn editing_one_file_reparses_only_that_file_and_writes_nothing_into_the_repo() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = repo(root.path(), 20);
        let index = CodeIndex::at(&root.path().join("state/code.db"));
        index.index(&repo, Duration::ZERO).expect("index");

        write(
            &repo,
            "src/m3.rs",
            "pub fn f3() -> u32 { 3 }\n\npub fn edited() {}\n",
        );
        write(&repo, "src/new.rs", "pub fn edited_too() { edited() }\n");
        write(&repo, "newmod/b.rs", "pub fn in_new_dir() { edited() }\n");
        let before = snapshot(&repo);

        let found = index.find(&repo, "edited").expect("find");
        assert_eq!(
            found.stats.parsed, 3,
            "the edited file and the two new ones"
        );
        assert_eq!(found.stats.pending, 0, "nothing left for later");
        assert_eq!(
            defs(&found),
            vec![("src/m3.rs".to_string(), 3)],
            "the edit shows at once"
        );
        assert_eq!(
            found
                .hits
                .iter()
                .filter(|hit| hit.role == "ref")
                .map(|hit| hit.path.as_str())
                .collect::<Vec<_>>(),
            vec!["newmod/b.rs", "src/new.rs"],
            "the calls in untracked files, also inside a new folder"
        );

        let again = index.find(&repo, "edited").expect("find again");
        assert_eq!(again.stats.parsed, 0, "a second query parses nothing");
        assert_eq!(
            snapshot(&repo),
            before,
            "no file in the repo or its .git changed"
        );

        fs::remove_file(repo.join("src/m3.rs")).expect("delete");
        let gone = index.find(&repo, "edited").expect("find after delete");
        assert!(
            defs(&gone).is_empty(),
            "a deleted file drops out of the view"
        );
    }

    #[test]
    fn vendored_generated_large_and_ignored_files_stay_out() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = repo(root.path(), 1);
        write(&repo, "vendor/dep.rs", "pub fn hidden() {}\n");
        write(
            &repo,
            "gen/out.rs",
            "// @generated by a tool\npub fn hidden() {}\n",
        );
        write(&repo, "lib/third.py", "def hidden():\n    pass\n");
        write(&repo, ".gitattributes", "lib/** linguist-vendored\n");
        write(
            &repo,
            "big.rs",
            &format!("pub fn hidden() {{}}\n//{}\n", "x".repeat(MAX_BYTES)),
        );
        run_git(&repo, &["add", "-A"]);
        run_git(&repo, &["commit", "-q", "-m", "more"]);
        write(&repo, ".gitignore", "ignored.rs\n");
        write(&repo, "ignored.rs", "pub fn hidden() {}\n");
        write(&repo, "lib/untracked.py", "def hidden():\n    pass\n");
        write(&repo, "kept.sh", "hidden() { :; }\n");

        let index = CodeIndex::at(&root.path().join("state/code.db"));
        let found = index.find(&repo, "hidden").expect("find");
        assert_eq!(
            defs(&found),
            vec![("kept.sh".to_string(), 1)],
            "only the plain untracked file"
        );
    }

    #[test]
    fn old_views_and_the_blobs_only_they_name_are_pruned() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = repo(root.path(), 1);
        let db = root.path().join("state/code.db");
        let index = CodeIndex::at(&db);
        for round in 0..5 {
            write(&repo, "src/m0.rs", &format!("pub fn round{round}() {{}}\n"));
            run_git(&repo, &["commit", "-q", "-am", "round"]);
            index.index(&repo, Duration::ZERO).expect("index");
        }

        let conn = open_writer(&db).expect("open");
        let views: i64 = conn
            .query_row("SELECT count(*) FROM views", [], |row| row.get(0))
            .expect("count");
        assert_eq!(views, VIEWS_KEPT, "the newest views stay");
        let rounds: Vec<String> = conn
            .prepare("SELECT name FROM blob_tags WHERE name LIKE 'round%' ORDER BY name")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows");
        assert_eq!(
            rounds,
            vec!["round2", "round3", "round4"],
            "tags of pruned blobs are gone"
        );
    }

    #[test]
    fn a_query_never_waits_for_another_indexer() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = repo(root.path(), 3);
        let index = CodeIndex::at(&root.path().join("state/code.db"));
        let held = index.lock(Duration::ZERO).expect("lock").expect("free");

        let start = Instant::now();
        let found = index.find(&repo, "shared").expect("find");
        assert!(start.elapsed() < NO_WAIT, "took {:?}", start.elapsed());
        assert_eq!(
            found.stats.pending, 4,
            "the files wait for the background indexer"
        );
        assert!(found.hits.is_empty(), "nothing is indexed yet");

        drop(held);
        let found = index.find(&repo, "shared").expect("find");
        assert_eq!(found.stats.parsed, 4, "the free lock lets the query index");
        assert_eq!(defs(&found).len(), 1, "definition");
    }

    #[test]
    fn a_busy_lock_starts_an_indexer_only_for_new_blobs_and_it_never_queues() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = repo(root.path(), 3);
        let index = CodeIndex::at(&root.path().join("state/code.db"));
        index.index(&repo, Duration::ZERO).expect("index");
        // A child another test forks keeps a copy of the lock's fd until it execs
        let held = index.lock(NO_WAIT).expect("lock").expect("free");

        // A new commit of known blobs leaves the stored view stale with nothing to parse
        run_git(&repo, &["commit", "-q", "--allow-empty", "-m", "empty"]);
        for _ in 0..3 {
            let found = index.find(&repo, "shared").expect("find");
            assert_eq!(found.stats.pending, 0, "nothing new to parse");
            assert_eq!(defs(&found).len(), 1, "answered from the known blobs");
        }
        assert!(
            index.started.lock().expect("started").is_empty(),
            "a stale view alone starts no indexer"
        );

        write(&repo, "src/new.rs", "pub fn new_one() {}\n");
        let found = index.find(&repo, "new_one").expect("find");
        assert_eq!(found.stats.pending, 1, "the new file waits");
        let started = index.started.lock().expect("started").clone();
        assert_eq!(started.len(), 1, "one indexer for the new blob");
        assert_eq!(
            started[0][..4],
            ["code", "index", "--wait", "0"],
            "it exits at once when the lock is still held"
        );
        drop(held);
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |row| row.get(0)).expect("count")
    }

    #[test]
    fn a_repo_queued_behind_a_long_index_is_indexed_after_it_with_no_timeout() {
        let root = tempfile::tempdir().expect("tempdir");
        let b = repo(&root.path().join("b"), 3);
        let c = repo(&root.path().join("c"), 3);
        write(&c, "src/only_c.rs", "pub fn only_c() {}\n");
        run_git(&c, &["add", "-A"]);
        run_git(&c, &["commit", "-q", "-m", "c"]);
        let mut index = CodeIndex::at(&root.path().join("state/code.db"));
        index.git_wait = Duration::from_secs(2);

        // Another indexer holds the lock past the git deadline, as a first index of a big repo does
        let hold = index.git_wait + Duration::from_secs(1);
        let held = index.lock(Duration::ZERO).expect("lock").expect("free");
        let (stop, stopped) = mpsc::channel::<()>();
        let holder = thread::spawn(move || {
            let _ = stopped.recv_timeout(hold);
            drop(held);
        });
        let queued = index.index(&c, Duration::ZERO).expect("queue c");
        assert!(
            queued.queued,
            "c waits in the queue, no process waits for it"
        );

        let start = Instant::now();
        let stats = index
            .index(&b, BLOCKED)
            .expect("b indexes once the lock is free");
        assert!(start.elapsed() >= hold, "b waited for the holder");
        assert_eq!(stats.parsed, 4, "every file of b");
        drop(stop);
        holder.join().expect("holder");

        let found = index.find(&c, "only_c").expect("find c");
        assert_eq!(
            found.stats.parsed, 0,
            "the indexer of b also indexed the queued c"
        );
        assert_eq!(defs(&found).len(), 1, "definition");
        assert!(
            index.queued().expect("queue").is_empty(),
            "the queue is empty"
        );
    }

    #[test]
    fn a_query_after_a_save_writes_only_its_own_worktree() {
        let root = tempfile::tempdir().expect("tempdir");
        let db = root.path().join("state/code.db");
        let index = CodeIndex::at(&db);
        let repos: Vec<PathBuf> = (0..10)
            .map(|i| {
                let repo = repo(&root.path().join(format!("r{i}")), 1);
                write(&repo, "src/own.rs", &format!("pub fn own{i}() {{}}\n"));
                index.index(&repo, Duration::ZERO).expect("index");
                fs::canonicalize(repo).expect("canonical")
            })
            .collect();
        let conn = open_writer(&db).expect("open");
        let others = |conn: &Connection| -> Vec<(String, String, i64, i64)> {
            conn.prepare(
                "SELECT worktree, head, index_mtime, used_at FROM views WHERE worktree != ?1 ORDER BY worktree",
            )
            .expect("prepare")
            .query_map([repos[1].to_string_lossy()], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
        };

        fs::remove_dir_all(&repos[0]).expect("remove a worktree");
        let views = others(&conn);
        let blobs = count(&conn, "SELECT count(*) FROM blobs");
        write(&repos[1], "src/m0.rs", "pub fn saved() {}\n");
        let found = index.find(&repos[1], "saved").expect("find");
        assert_eq!(defs(&found).len(), 1, "the save shows at once");
        assert_eq!(
            others(&conn),
            views,
            "no other worktree's view changed, also a gone one"
        );
        assert_eq!(
            count(&conn, "SELECT count(*) FROM blobs"),
            blobs + 1,
            "the new blob, and no blob is pruned"
        );

        index.index(&repos[2], Duration::ZERO).expect("index");
        assert_eq!(
            others(&conn).len(),
            views.len() - 1,
            "the indexer drops the gone worktree"
        );
        assert_eq!(
            count(&conn, "SELECT count(*) FROM blob_tags WHERE name = 'own0'"),
            0,
            "and the blobs only it named"
        );
    }

    #[test]
    fn a_committed_file_over_the_limit_is_never_read() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = repo(root.path(), 1);
        write(&repo, "bundle.js", &format!("//{}\n", "x".repeat(50 << 20)));
        run_git(&repo, &["add", "-A"]);
        run_git(&repo, &["commit", "-q", "-m", "bundle"]);
        let db = root.path().join("state/code.db");
        let index = CodeIndex::at(&db);

        let stats = index.index(&repo, Duration::ZERO).expect("index");
        assert_eq!(stats.parsed, 3, "the two Rust files and the bundle");
        assert!(stats.bytes < MAX_BYTES, "read {} bytes", stats.bytes);
        let conn = open_writer(&db).expect("open");
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM blobs WHERE skipped = 'over 1 MB'"
            ),
            1,
            "the bundle is marked by its size"
        );
    }

    #[test]
    fn an_indexer_that_dies_midway_leaves_its_parsed_blobs_for_the_next_run() {
        let root = tempfile::tempdir().expect("tempdir");
        let other = repo(&root.path().join("other"), 0);
        let repo = repo(root.path(), 300);
        let mut index = CodeIndex::at(&root.path().join("state/code.db"));
        index.batches = 1;
        index
            .index(&repo, Duration::ZERO)
            .expect_err("the run stops after one batch");
        index.batches = usize::MAX;

        // Another repo's run prunes the blobs no view names
        index.index(&other, Duration::ZERO).expect("index other");
        let resumed = index.index(&repo, Duration::ZERO).expect("resume");
        assert_eq!(
            resumed.parsed,
            301 - BATCH,
            "only the blobs the first run did not reach"
        );
    }

    #[test]
    fn untracked_environments_and_build_output_stay_out_and_untracked_files_are_capped() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = repo(root.path(), 1);
        write(&repo, "build/tool.rs", "pub fn tool() { hidden() }\n");
        run_git(&repo, &["add", "-A"]);
        run_git(&repo, &["commit", "-q", "-m", "tool"]);
        for i in 0..5000 {
            write(
                &repo,
                &format!("venv/lib/m{i}.py"),
                "def hidden():\n    pass\n",
            );
        }
        write(&repo, ".venv/lib/a.py", "def hidden():\n    pass\n");
        write(&repo, "target/debug/out.rs", "pub fn hidden() {}\n");
        let index = CodeIndex::at(&root.path().join("state/code.db"));
        index.index(&repo, Duration::ZERO).expect("index");

        let start = Instant::now();
        let found = index.find(&repo, "hidden").expect("find");
        assert!(start.elapsed() < NO_WAIT, "took {:?}", start.elapsed());
        assert_eq!(found.stats.files, 3, "the tracked files, build/ included");
        assert_eq!(found.stats.pending, 0, "nothing left unread");
        assert!(defs(&found).is_empty(), "no definition from venv or target");

        for i in 0..UNTRACKED_MAX + 50 {
            write(
                &repo,
                &format!("scratch/s{i}.py"),
                "def same():\n    pass\n",
            );
        }
        let found = index.find(&repo, "same").expect("find");
        assert_eq!(found.stats.pending, 50, "the files past the cap");
        assert_eq!(defs(&found).len(), UNTRACKED_MAX, "the files under it");
    }

    #[test]
    fn code_that_names_a_generated_marker_outside_a_comment_is_indexed() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = repo(root.path(), 1);
        write(
            &repo,
            "src/markers.rs",
            "const MARKERS: [&str; 2] = [\"@generated\", \"DO NOT EDIT\"];\n\npub fn named_markers() {}\n",
        );
        write(
            &repo,
            "gen.py",
            "# DO NOT EDIT\ndef named_markers():\n    pass\n",
        );
        let index = CodeIndex::at(&root.path().join("state/code.db"));
        let found = index.find(&repo, "named_markers").expect("find");
        assert_eq!(
            defs(&found),
            vec![("src/markers.rs".to_string(), 3)],
            "only the comment marks a file generated"
        );
    }

    #[test]
    fn a_version_1_code_db_parses_every_blob_again() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = repo(root.path(), 2);
        let db = root.path().join("state/code.db");
        let index = CodeIndex::at(&db);
        index.index(&repo, Duration::ZERO).expect("index");
        let conn = Connection::open(&db).expect("open");
        conn.execute_batch("DELETE FROM blob_tags; PRAGMA user_version = 1;")
            .expect("downgrade");
        drop(conn);

        let stats = index.index(&repo, Duration::ZERO).expect("index again");
        assert_eq!(stats.parsed, 3, "every blob is parsed with the new queries");
        let found = index.find(&repo, "shared").expect("find");
        assert_eq!(defs(&found).len(), 1, "the tags are back");
    }

    #[test]
    fn stray_queue_files_are_removed_and_the_indexer_returns() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = repo(root.path(), 1);
        let index = Arc::new(CodeIndex::at(&root.path().join("state/code.db")));
        let queue = index.queue_dir();
        fs::create_dir_all(&queue).expect("queue");
        fs::write(queue.join("0".repeat(40)), "").expect("empty");
        fs::write(queue.join(".DS_Store"), b"\0\0\x01Bud1").expect("ds_store");

        let (done, finished) = mpsc::channel();
        let worker = {
            let index = Arc::clone(&index);
            thread::spawn(move || {
                let _ = done.send(index.index(&repo, Duration::ZERO));
            })
        };
        finished
            .recv_timeout(BLOCKED)
            .expect("index returns")
            .expect("index");
        worker.join().expect("worker");
        let left: Vec<_> = fs::read_dir(&queue).expect("read").collect();
        assert!(left.is_empty(), "the stray files and the entry are gone");
    }

    #[test]
    fn a_removed_worktree_queued_first_does_not_starve_a_real_one() {
        let root = tempfile::tempdir().expect("tempdir");
        let gone = repo(&root.path().join("a"), 1);
        let real = repo(&root.path().join("z"), 1);
        write(&real, "src/only_real.rs", "pub fn only_real() {}\n");
        let index = CodeIndex::at(&root.path().join("state/code.db"));
        index.enqueue(&gone).expect("queue gone");
        index.enqueue(&real).expect("queue real");
        fs::remove_dir_all(&gone).expect("remove");

        index.kick();
        let started = index.started.lock().expect("started").clone();
        assert_eq!(started.len(), 1, "one indexer");
        assert!(
            started[0]
                .last()
                .is_some_and(|dir| dir.ends_with("/z/repo")),
            "for the real worktree: {started:?}"
        );
        index.index(&real, Duration::ZERO).expect("index");
        assert_eq!(index.queued().expect("queue").len(), 0);
    }

    #[test]
    fn a_request_queued_during_a_pass_is_indexed_before_the_pass_ends() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = repo(root.path(), 1);
        let index = Arc::new(CodeIndex::at(&root.path().join("state/code.db")));
        index.index(&repo, Duration::ZERO).expect("first index");
        write(&repo, "src/edit.rs", "pub fn edited_during() {}\n");

        // The edit lands mid pass, and the indexer a query starts finds the lock busy and exits
        let queue = Arc::clone(&index);
        let top = fs::canonicalize(&repo).expect("canonical");
        *index.mid_pass.lock().expect("mid_pass") = Some(Box::new(move || {
            queue.enqueue(&top).expect("queue again");
        }));
        // Drain runs directly, so the hook fires in its pass and not in the caller's own entry
        let top = fs::canonicalize(&repo).expect("canonical");
        index.enqueue(&top).expect("queue");
        let lock = index.lock(Duration::ZERO).expect("lock").expect("free");
        let conn = open_writer(&index.db).expect("writer");
        let start = Instant::now();
        index.drain(&conn, lock).expect("drain");
        assert!(start.elapsed() < NO_WAIT, "took {:?}", start.elapsed());
        assert!(
            index.queued().expect("queue").is_empty(),
            "the request is not left queued with no holder"
        );
        let found = index.find(&repo, "edited_during").expect("find");
        assert_eq!(found.stats.pending, 0, "indexed, not waiting");
        assert_eq!(defs(&found).len(), 1, "definition");
    }

    #[test]
    fn the_indexer_reads_at_most_the_untracked_byte_budget() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = repo(root.path(), 1);
        for i in 0..10 {
            let mut text = format!("def f{i}():\n    pass\n");
            let pad = "x".repeat(MAX_BYTES - text.len() - 2);
            text.extend(["#", &pad, "\n"]);
            write(&repo, &format!("scratch/s{i}.py"), &text);
        }
        let (top, git_dir) = git::discover(&repo, Instant::now() + NO_WAIT).expect("discover");
        let cap = Untracked {
            files: UNTRACKED_MAX,
            bytes: 4 << 20,
        };
        let view = view_of(None, &top, &git_dir, cap, Instant::now() + NO_WAIT).expect("view");
        let read: usize = view.dirty.values().map(Vec::len).sum();
        assert!(read <= 4 << 20, "read {read} bytes");
        assert_eq!(view.dirty.len(), 4);
        assert_eq!(view.unread, 6, "the rest count as unread");
    }

    #[test]
    fn queued_skips_a_stray_file_without_reading_it() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = repo(root.path(), 1);
        let index = CodeIndex::at(&root.path().join("state/code.db"));
        index.enqueue(&repo).expect("queue");
        let stray = index.queue_dir().join("stray");
        fs::write(&stray, vec![b'/'; 1 << 20]).expect("stray");
        let found = index.queued().expect("queued");
        assert_eq!(found.len(), 1, "only the real entry");
        assert!(stray.exists(), "left alone, not removed");
    }

    #[test]
    fn the_indexer_reads_at_most_the_untracked_cap() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = repo(root.path(), 1);
        for i in 0..5000 {
            write(
                &repo,
                &format!("scratch/s{i}.py"),
                "def same():\n    pass\n",
            );
        }
        let index = CodeIndex::at(&root.path().join("state/code.db"));
        let stats = index.index(&repo, Duration::ZERO).expect("index");
        assert_eq!(stats.files, 2 + UNTRACKED_MAX, "tracked plus the cap");
        assert_eq!(stats.pending, 5000 - UNTRACKED_MAX, "the rest is pending");
    }

    #[test]
    fn a_newer_code_db_is_refused() {
        let root = tempfile::tempdir().expect("tempdir");
        let db = root.path().join("code.db");
        let conn = Connection::open(&db).expect("open");
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .expect("version");
        drop(conn);
        let err = open_writer(&db).expect_err("refused");
        assert!(format!("{err:#}").contains("newer brain"), "{err:#}");
    }

    #[test]
    fn a_dirty_blob_oid_matches_git_hash_object() {
        let root = tempfile::tempdir().expect("tempdir");
        let file = root.path().join("a.rs");
        fs::write(&file, "fn main() {}\n").expect("write");
        let out = Command::new("git")
            .args(["hash-object", "--no-filters"])
            .arg(&file)
            .output()
            .expect("hash-object");
        assert_eq!(
            git::blob_oid(b"fn main() {}\n", git::ObjectFormat::Sha1),
            String::from_utf8_lossy(&out.stdout).trim(),
            "same oid as git"
        );
    }
}
