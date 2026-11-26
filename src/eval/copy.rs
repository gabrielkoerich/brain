//! `--copy-of`: an eval runs on its own copy of an index, in a temp folder it removes when it ends.
//! A run killed with SIGKILL leaves its folder, and the next run under the same `--copy-dir` removes it

use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use std::{process, thread};

use anyhow::{Context as _, Result, bail};
use rusqlite::Connection;
use rusqlite::backup::{Backup, StepResult};
use tempfile::Builder;
use tokio::runtime;
use tokio::signal::unix::{self, SignalKind};

use crate::config::{Config, SESSIONS};
use crate::store::scrub::free_in;
use crate::store::sqlite;

/// Every copy folder's name starts with this, and the sweep looks at no other folder
pub const PREFIX: &str = "brain-eval-copy-";
/// The file in a copy folder that holds the pid of the run that made it
pub const PID_FILE: &str = "brain-eval-copy.pid";
/// The copy inside a copy folder. A rebuild moves what the copy holds aside, and the pid file stays
/// where the sweep looks
const COPY: &str = "copy";
/// How long a backup retries a source that a writer holds locked
const BUSY_WAIT: Duration = Duration::from_secs(30);

/// Copy folders that exist now, which the signal handler removes before the process exits
static PENDING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static HANDLER: OnceLock<()> = OnceLock::new();
/// Set by the signal handler before it removes the folders. The run then never exits on its own,
/// so its exit code is the signal's and it cannot outlive the removal
static STOPPING: AtomicBool = AtomicBool::new(false);
/// How long the signal handler keeps trying to remove a folder the run still writes into
const REMOVE_WAIT: Duration = Duration::from_secs(5);

/// What the folder `--copy-of` names holds
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A brain data folder, which a running server may be writing: `index.db` and `personal.db`
    Data,
    /// A folder `brain eval locomo --index` or `longmemeval --index` kept: its key, its two
    /// databases under `data/` and the documents it ingested
    Kept,
}

impl Kind {
    fn databases(self) -> [&'static str; 2] {
        match self {
            Self::Data => ["index.db", "personal.db"],
            Self::Kept => ["data/index.db", "data/personal.db"],
        }
    }

    /// Files and folders copied as they are. A kept index writes them before its key and never
    /// again, and the copy holds the folder's writer lock meanwhile
    fn plain(self) -> &'static [&'static str] {
        match self {
            Self::Data => &[],
            Self::Kept => &["index.json", "data/raw", "vault"],
        }
    }
}

pub struct Request<'a> {
    pub source: &'a Path,
    pub kind: Kind,
    /// `--copy-dir`, where the copy folder is made
    pub dir: &'a Path,
    /// The free bytes on the filesystem of a folder, `None` when it cannot be read
    pub free: &'a dyn Fn(&Path) -> Option<u64>,
}

/// A copy folder. `remove` removes it and says when that failed, and a drop removes it too
#[derive(Debug)]
pub struct Copy {
    /// The folder under `--copy-dir`, which holds the pid file and the copy
    folder: PathBuf,
    root: PathBuf,
    source: PathBuf,
    kind: Kind,
}

impl Copy {
    /// The copy of the folder `--copy-of` named
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The config of a search on the copy: its data folder is the copy, and session files are
    /// read from the source's `raw`, since a copy holds only the databases
    pub fn config(&self, config: &Config) -> Config {
        let mut searched = config.clone();
        searched.data_dir.clone_from(&self.root);
        if self.kind == Kind::Data && searched.source(SESSIONS).is_none() {
            let mut sessions = config.sessions_source();
            sessions.path = self.source.join("raw");
            searched.sources.push(sessions);
        }

        searched
    }

    /// The folder under `--copy-dir` that `remove` removes
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    pub fn remove(self) -> Result<()> {
        wait_if_stopping();
        let result = remove_now(&self.folder);
        unregister(&self.folder);
        result
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        wait_if_stopping();
        if !pending(&self.folder) {
            return;
        }

        if let Err(err) = remove_now(&self.folder) {
            eprintln!("eval copy: {err:#}");
        }
        unregister(&self.folder);
    }
}

/**
 * Installs the SIGINT and SIGTERM handler that removes every copy folder of this process and
 * exits, 130 on SIGINT and 143 on SIGTERM. Install it before `make`, so no signal finds a folder
 * and no handler. It runs once per process
 **/
pub fn remove_on_signal() -> Result<()> {
    if HANDLER.get().is_some() {
        return Ok(());
    }

    let rt = runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("start the signal runtime")?;
    let (mut term, mut int) = rt
        .block_on(async {
            Ok::<_, io::Error>((
                unix::signal(SignalKind::terminate())?,
                unix::signal(SignalKind::interrupt())?,
            ))
        })
        .context("listen for SIGINT and SIGTERM")?;
    thread::Builder::new()
        .name("eval-copy-signal".to_string())
        .spawn(move || {
            let code = rt.block_on(async {
                tokio::select! {
                    _ = term.recv() => 143,
                    _ = int.recv() => 130,
                }
            });
            STOPPING.store(true, Ordering::SeqCst);
            let folders = PENDING
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            for folder in folders {
                if let Err(err) = remove_racing(&folder) {
                    eprintln!("eval copy: {err:#}");
                }
            }
            let _ = io::stdout().flush();
            let _ = io::stderr().flush();
            // SAFETY: `_exit` takes a plain status and has no preconditions. It skips the static
            // destructors, which may run under a model thread that is still inside ONNX Runtime
            unsafe { libc::_exit(code) }
        })
        .context("start the signal thread")?;
    let _ = HANDLER.set(());
    Ok(())
}

/// The free bytes on the filesystem that holds `dir`
pub fn free_bytes(dir: &Path) -> Option<u64> {
    free_in(dir)
}

/**
 * Removes the leftovers of killed runs under `dir`, then copies the index of `source` into a new
 * folder there. Each database goes through SQLite's online backup in one step, so it is the
 * snapshot of one read transaction and a server writing the source neither blocks it nor tears it
 **/
pub fn make(req: &Request<'_>) -> Result<Copy> {
    let source = req.source;
    if req.kind == Kind::Kept && !source.join("index.json").is_file() {
        bail!(
            "{} holds no finished eval index: it has no index.json",
            source.display()
        );
    }

    fs::create_dir_all(req.dir).with_context(|| format!("create {}", req.dir.display()))?;
    sweep(req.dir);
    let need = size(source, req.kind)?;
    let free = (req.free)(req.dir)
        .with_context(|| format!("cannot read the free space of {}", req.dir.display()))?;
    let twice = need.saturating_mul(2);
    if free < twice {
        bail!(
            "{} has {} free, and a copy of {} needs twice its {}, {}. Free some space or pass --copy-dir",
            req.dir.display(),
            human(free),
            source.display(),
            human(need),
            human(twice)
        );
    }

    // An eval that rebuilds a kept index holds this lock, and its files must not move under the copy
    let _lock = match req.kind {
        Kind::Kept => hold(source)?,
        Kind::Data => None,
    };
    let folder = Builder::new()
        .prefix(PREFIX)
        .tempdir_in(req.dir)
        .with_context(|| format!("create a copy folder in {}", req.dir.display()))?
        .keep();
    // A handler that took the list before this push never sees the folder, so the run removes it
    let stopping = {
        let mut pending = PENDING.lock().unwrap_or_else(PoisonError::into_inner);
        let stopping = STOPPING.load(Ordering::SeqCst);
        if !stopping {
            pending.push(folder.clone());
        }
        stopping
    };
    if stopping {
        let _ = remove_now(&folder);
        wait_if_stopping();
    }

    let copy = Copy {
        root: folder.join(COPY),
        folder,
        source: source.to_path_buf(),
        kind: req.kind,
    };
    fs::write(copy.folder.join(PID_FILE), process::id().to_string())
        .with_context(|| format!("write the pid file of {}", copy.folder.display()))?;
    make_dir(&copy.root)?;
    for name in req.kind.databases() {
        let to = copy.root.join(name);
        if let Some(parent) = to.parent() {
            make_dir(parent)?;
        }
        backup(&source.join(name), &to)?;
    }
    for name in req.kind.plain() {
        copy_plain(&source.join(name), &copy.root.join(name))?;
    }
    eprintln!(
        "eval copy: {} copied to {} ({})",
        source.display(),
        copy.root.display(),
        human(need)
    );
    Ok(copy)
}

/// Runs `run` on the copy, then removes it. A removal that fails fails the run after `run` printed
/// its results, and it is reported beside an error of `run`
pub fn run_in<T>(copy: Option<Copy>, run: impl FnOnce(Option<&Copy>) -> Result<T>) -> Result<T> {
    let result = run(copy.as_ref());
    let Some(copy) = copy else {
        return result;
    };

    let shown = copy.folder.display().to_string();
    match (result, copy.remove()) {
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_), Err(err)) => Err(err.context(format!("remove the eval copy {shown}"))),
        (Err(err), Ok(())) => Err(err),
        (Err(err), Err(removal)) => {
            eprintln!("eval copy: {removal:#}");
            Err(err)
        }
    }
}

/**
 * Removes each folder under `dir` that is a leftover of a run that is gone: its name starts with
 * `PREFIX` and it holds a `PID_FILE` whose process is not alive. A folder with no pid file may be
 * one another run is making, and a live pid may be another run, so both stay
 **/
pub fn sweep(dir: &Path) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return removed;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(pid) = leftover_pid(&path) else {
            continue;
        };
        if alive(pid) {
            continue;
        }

        match remove_now(&path) {
            Ok(()) => {
                eprintln!(
                    "eval copy: removed {}, left by process {pid}, which is gone",
                    path.display()
                );
                removed.push(path);
            }
            Err(err) => eprintln!("eval copy: {err:#}"),
        }
    }
    removed
}

/// The pid a leftover copy folder records, `None` for anything that is not one
fn leftover_pid(path: &Path) -> Option<libc::pid_t> {
    let name = path.file_name()?.to_str()?;
    if !name.starts_with(PREFIX) || name.len() == PREFIX.len() {
        return None;
    }

    // A symlink with the prefix is not a folder this code made
    if !fs::symlink_metadata(path).ok()?.is_dir() {
        return None;
    }

    let pid_file = path.join(PID_FILE);
    if !fs::symlink_metadata(&pid_file).ok()?.is_file() {
        return None;
    }

    let pid: libc::pid_t = fs::read_to_string(pid_file).ok()?.trim().parse().ok()?;
    // 0 and negative pids name process groups for kill, never one process
    (pid > 0).then_some(pid)
}

fn alive(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 sends nothing, kill only checks that the pid exists
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }

    // EPERM is a live process of another user
    io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

fn pending(root: &Path) -> bool {
    PENDING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .any(|folder| folder == root)
}

fn unregister(root: &Path) {
    PENDING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|folder| folder != root);
}

/**
 * The run goes on while the handler removes its folder and may add a file to it meanwhile, or make
 * the folder again, so a failed removal is tried again and the folder must stay gone between two
 * checks. A loaded machine can hold the run in a write for long, so the tries end at a time, not
 * at a count
 **/
fn remove_racing(root: &Path) -> Result<()> {
    let deadline = Instant::now() + REMOVE_WAIT;
    loop {
        let removed = remove_now(root);
        if removed.is_ok() {
            thread::yield_now();
            if !root.exists() {
                return Ok(());
            }
        }

        if Instant::now() >= deadline {
            return removed.and_then(|()| bail!("{} came back after its removal", root.display()));
        }

        thread::sleep(Duration::from_millis(20));
    }
}

/**
 * Makes one folder of a copy, whose parent the copy already holds. Never `create_dir_all`, which
 * would make a folder the signal handler just removed again, with no pid file for a sweep to find
 **/
fn make_dir(dir: &Path) -> Result<()> {
    match fs::create_dir(dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err).with_context(|| format!("create {}", dir.display())),
    }
}

/// A run that ends while the signal handler removes its folders would exit with its own code, so
/// it waits for the handler, which exits the process
fn wait_if_stopping() {
    while STOPPING.load(Ordering::SeqCst) {
        thread::park();
    }
}

fn remove_now(root: &Path) -> Result<()> {
    match fs::remove_dir_all(root) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("remove {}", root.display())),
    }
}

/// Takes the writer lock of a kept index through a read-only handle, so no run rebuilds it while it
/// is copied. A folder with no lock file was never opened by a writer
fn hold(source: &Path) -> Result<Option<File>> {
    let lock = sqlite::lock_path(&source.join("data/index.db"));
    let file = match File::open(&lock) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("open {}", lock.display())),
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => bail!(
            "another run holds the writer lock of {}, so it may be rebuilding it. Copy it when that run ends",
            source.display()
        ),
        Err(TryLockError::Error(err)) => {
            Err(err).with_context(|| format!("lock {}", lock.display()))
        }
    }
}

/// The bytes the copy writes at most: each database with its WAL, and the plain files
fn size(source: &Path, kind: Kind) -> Result<u64> {
    let mut total = 0_u64;
    for name in kind.databases() {
        let path = source.join(name);
        let meta =
            fs::metadata(&path).with_context(|| format!("missing index {}", path.display()))?;
        let mut wal = path.into_os_string();
        wal.push("-wal");
        let wal = fs::metadata(&wal).map_or(0, |meta| meta.len());
        total = total.saturating_add(meta.len()).saturating_add(wal);
    }
    for name in kind.plain() {
        total = total.saturating_add(tree_size(&source.join(name))?);
    }
    Ok(total)
}

fn tree_size(path: &Path) -> Result<u64> {
    let mut total = 0_u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(path) = stack.pop() {
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
        };
        if meta.is_dir() {
            for entry in fs::read_dir(&path).with_context(|| format!("read {}", path.display()))? {
                stack.push(
                    entry
                        .with_context(|| format!("read {}", path.display()))?
                        .path(),
                );
            }
        } else if meta.is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    Ok(total)
}

/// Copies one database with the online backup API from a read-only connection
fn backup(from: &Path, to: &Path) -> Result<()> {
    let src = sqlite::open_reader(from)?;
    let mut dst = Connection::open(to).with_context(|| format!("create {}", to.display()))?;
    let started = Instant::now();
    {
        let backup = Backup::new(&src, &mut dst)
            .with_context(|| format!("start the backup of {}", from.display()))?;
        // All pages in one step, since a step that another process's commit interrupts starts over
        loop {
            match backup
                .step(-1)
                .with_context(|| format!("back up {}", from.display()))?
            {
                StepResult::Done => break,
                StepResult::Busy | StepResult::Locked if started.elapsed() > BUSY_WAIT => bail!(
                    "{} stayed locked for {} s, so it was not copied",
                    from.display(),
                    BUSY_WAIT.as_secs()
                ),
                _ => thread::sleep(Duration::from_millis(50)),
            }
        }
    }
    dst.close()
        .map_err(|(_, err)| err)
        .with_context(|| format!("close {}", to.display()))?;
    Ok(())
}

/// Copies a file or a folder tree as it is. Symlinks and other special files are skipped
fn copy_plain(from: &Path, to: &Path) -> Result<()> {
    let mut stack = vec![(from.to_path_buf(), to.to_path_buf())];
    while let Some((from, to)) = stack.pop() {
        let meta = match fs::symlink_metadata(&from) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err).with_context(|| format!("read {}", from.display())),
        };
        if meta.is_dir() {
            make_dir(&to)?;
            for entry in fs::read_dir(&from).with_context(|| format!("read {}", from.display()))? {
                let entry = entry.with_context(|| format!("read {}", from.display()))?;
                stack.push((entry.path(), to.join(entry.file_name())));
            }
        } else if meta.is_file() {
            fs::copy(&from, &to)
                .with_context(|| format!("copy {} to {}", from.display(), to.display()))?;
        }
    }
    Ok(())
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "a size shown to one decimal needs no exact value"
)]
fn human(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = "bytes";
    for each in UNITS {
        if value < 1000.0 {
            break;
        }

        value /= 1000.0;
        unit = each;
    }
    if unit == "bytes" {
        format!("{bytes} bytes")
    } else {
        format!("{value:.1} {unit} ({bytes} bytes)")
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;
    use std::process::Command;

    use tempfile::TempDir;

    use super::*;
    use crate::eval::index::temp_config;
    use crate::store::db::Writer;
    use crate::{config, upkeep::ingest};

    struct Live {
        dir: TempDir,
        config: Config,
    }

    impl Live {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let vault = dir.path().join("vault");
            let data = dir.path().join("data");
            fs::create_dir_all(vault.join("notes")).unwrap();
            fs::create_dir_all(&data).unwrap();
            fs::write(
                vault.join("notes/cafe.md"),
                "---\nname: cafe\nscope: global\n---\n\nTomei café com pão de queijo.\n",
            )
            .unwrap();
            let config = config::parse(&format!(
                "vault = {vault:?}\ndata_dir = {data:?}\n[[sources]]\nname = \"vault\"\npath = {vault:?}\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n",
                vault = vault.display().to_string(),
                data = data.display().to_string(),
            ))
            .unwrap();
            ingest::run(&config).unwrap();
            Self { dir, config }
        }

        fn copies(&self) -> PathBuf {
            let copies = self.dir.path().join("copies");
            fs::create_dir_all(&copies).unwrap();
            copies
        }
    }

    fn copy_of(source: &Path, kind: Kind, dir: &Path) -> Result<Copy> {
        make(&Request {
            source,
            kind,
            dir,
            free: &|_| Some(u64::MAX),
        })
    }

    /// The rows of every table a read-only connection sees, by table name
    fn rows(path: &Path) -> Vec<(String, i64)> {
        let conn = sqlite::open_reader(path).unwrap();
        let names: Vec<String> = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table'
                 AND sql NOT LIKE 'CREATE VIRTUAL%' ORDER BY name",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        names
            .into_iter()
            .map(|name| {
                let count = conn
                    .query_row(&format!("SELECT count(*) FROM \"{name}\""), [], |row| {
                        row.get(0)
                    })
                    .unwrap();
                (name, count)
            })
            .collect()
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(PREFIX))
            .collect()
    }

    #[test]
    fn a_copy_beside_an_open_write_transaction_holds_what_was_committed() {
        let live = Live::new();
        let index = live.config.index_db();
        fs::write(live.config.data_dir.join("server.json"), "{}").unwrap();
        // Committed rows that stay in the WAL, since this connection never checkpoints
        let writer = Connection::open(&index).unwrap();
        writer
            .execute_batch(
                "PRAGMA wal_autocheckpoint = 0;
                 CREATE TABLE copy_probe (x);
                 INSERT INTO copy_probe VALUES (1), (2), (3);",
            )
            .unwrap();
        writer
            .execute_batch(
                "BEGIN IMMEDIATE;
                 INSERT INTO copy_probe VALUES (99);
                 CREATE TABLE uncommitted (x);",
            )
            .unwrap();
        let mut wal = index.clone().into_os_string();
        wal.push("-wal");
        assert!(
            fs::metadata(&wal).unwrap().len() > 0,
            "the test needs a WAL"
        );
        let committed = rows(&index);
        let personal = rows(&live.config.personal_db());

        let copies = live.copies();
        let copy = copy_of(&live.config.data_dir, Kind::Data, &copies).unwrap();
        let copied = copy.root().join("index.db");
        assert_eq!(rows(&copied), committed);
        assert_eq!(rows(&copy.root().join("personal.db")), personal);
        assert!(
            committed.contains(&("copy_probe".to_string(), 3)),
            "{committed:?}"
        );
        assert!(
            !committed.iter().any(|(name, _)| name == "uncommitted"),
            "{committed:?}"
        );
        let mut files: Vec<String> = fs::read_dir(copy.root())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            // The read-only connections of `rows` leave the WAL files of the copy on Linux
            .filter(|name| !name.ends_with("-wal") && !name.ends_with("-shm"))
            .collect();
        files.sort();
        assert_eq!(
            files,
            ["index.db", "personal.db"],
            "only the databases are copied"
        );
        let searched = copy.config(&live.config);
        assert_eq!(searched.data_dir, copy.root());
        assert_eq!(
            searched.source_named(SESSIONS).unwrap().path,
            live.config.raw_dir(),
            "session files are read from the source"
        );
        writer.execute_batch("ROLLBACK").unwrap();

        let folder = copy.folder().to_path_buf();
        copy.remove().unwrap();
        assert!(!folder.exists());
        assert_eq!(leftovers(&copies), Vec::<String>::new());
    }

    #[test]
    fn a_disk_too_small_refuses_and_copies_nothing() {
        let live = Live::new();
        let copies = live.copies();
        let need = size(&live.config.data_dir, Kind::Data).unwrap();
        let free = need * 2 - 1;
        let err = make(&Request {
            source: &live.config.data_dir,
            kind: Kind::Data,
            dir: &copies,
            free: &|_| Some(free),
        })
        .unwrap_err();
        let message = format!("{err:#}");
        for part in [
            format!("({free} bytes)"),
            format!("({need} bytes)"),
            copies.display().to_string(),
        ] {
            assert!(message.contains(&part), "{part} is not in: {message}");
        }
        assert!(fs::read_dir(&copies).unwrap().next().is_none(), "{message}");

        let unknown = make(&Request {
            source: &live.config.data_dir,
            kind: Kind::Data,
            dir: &copies,
            free: &|_| None,
        })
        .unwrap_err();
        assert!(format!("{unknown:#}").contains("free space"), "{unknown:#}");
        assert!(fs::read_dir(&copies).unwrap().next().is_none());
    }

    #[test]
    fn the_sweep_removes_a_dead_run_folder_and_leaves_every_other() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let folder = |name: &str, pid: Option<u32>| {
            let path = dir.path().join(name);
            fs::create_dir_all(path.join("copy")).unwrap();
            fs::write(path.join("copy/index.db"), "x").unwrap();
            if let Some(pid) = pid {
                fs::write(path.join(PID_FILE), pid.to_string()).unwrap();
            }
            path
        };
        let gone = folder(&format!("{PREFIX}gone"), Some(dead));
        let live = folder(&format!("{PREFIX}live"), Some(process::id()));
        let making = folder(&format!("{PREFIX}making"), None);
        let other = folder("not-a-copy", Some(dead));
        let target = folder("target", Some(dead));
        let link = dir.path().join(format!("{PREFIX}link"));
        symlink(&target, &link).unwrap();

        let removed = sweep(dir.path());
        assert_eq!(removed.len(), 1, "{removed:?}");
        assert_eq!(removed[0], gone);
        assert!(!gone.exists());
        for kept in [&live, &making, &other, &target, &link] {
            assert!(kept.exists(), "{} was removed", kept.display());
        }
    }

    #[test]
    fn run_in_removes_the_copy_when_the_run_passes_and_when_it_fails() {
        let live = Live::new();
        let copies = live.copies();
        let copy = copy_of(&live.config.data_dir, Kind::Data, &copies).unwrap();
        let passed = run_in(Some(copy), |copy| {
            let copy = copy.expect("a copy");
            assert!(copy.root().join("index.db").is_file());
            Ok(copy.folder().to_path_buf())
        })
        .unwrap();
        assert!(!passed.exists());

        let copy = copy_of(&live.config.data_dir, Kind::Data, &copies).unwrap();
        let folder = copy.folder().to_path_buf();
        let failed = run_in(Some(copy), |_| -> Result<()> { bail!("the eval failed") });
        assert!(format!("{:#}", failed.unwrap_err()).contains("the eval failed"));
        assert!(!folder.exists());
        assert_eq!(leftovers(&copies), Vec::<String>::new());
    }

    #[test]
    fn a_kept_index_is_copied_without_its_lock_and_refused_while_a_run_holds_it() {
        let dir = tempfile::tempdir().unwrap();
        let kept = dir.path().join("kept");
        let config = temp_config(&kept).unwrap();
        let writer = Writer::spawn(&config.index_db(), &config.personal_db()).unwrap();
        fs::write(kept.join("index.json"), "{}").unwrap();
        fs::create_dir_all(config.raw_dir().join("locomo")).unwrap();
        fs::write(config.raw_dir().join("locomo/s1.md"), "a session").unwrap();
        fs::write(kept.join("vault/note.md"), "a note").unwrap();
        let copies = dir.path().join("copies");

        let busy = copy_of(&kept, Kind::Kept, &copies).unwrap_err();
        assert!(format!("{busy:#}").contains("writer lock"), "{busy:#}");
        assert_eq!(leftovers(&copies), Vec::<String>::new());
        drop(writer);

        let copy = copy_of(&kept, Kind::Kept, &copies).unwrap();
        for rel in [
            "index.json",
            "data/index.db",
            "data/personal.db",
            "data/raw/locomo/s1.md",
            "vault/note.md",
        ] {
            assert!(copy.root().join(rel).is_file(), "{rel} was not copied");
        }
        assert!(!sqlite::lock_path(&copy.root().join("data/index.db")).exists());
        assert_eq!(
            rows(&copy.root().join("data/index.db")),
            rows(&config.index_db())
        );
        // A rebuild in the copy moves its contents aside, and the pid file stays for the sweep
        assert!(copy.folder().join(PID_FILE).is_file());
        assert_eq!(copy.config(&config).sources, config.sources);

        fs::remove_file(kept.join("index.json")).unwrap();
        let unfinished = copy_of(&kept, Kind::Kept, &copies).unwrap_err();
        assert!(
            format!("{unfinished:#}").contains("index.json"),
            "{unfinished:#}"
        );
    }
}
