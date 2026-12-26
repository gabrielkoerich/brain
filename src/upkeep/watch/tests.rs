#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use std::{fs, mem, slice, thread};

use notify::PollWatcher;
use notify::event::ModifyKind;

use super::*;
use crate::clock;
use crate::store::sqlite::open_reader;
use crate::testing::{BLOCKED, NO_WAIT};
use crate::upkeep::ingest::run;
use crate::upkeep::probe::{WAIT, stall};

struct StopOnDrop(mpsc::Sender<()>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
    let file = fs::File::open(path).unwrap();
    file.sync_all().unwrap();
}

fn count_docs(path: &Path) -> i64 {
    let conn = open_reader(path).unwrap();
    conn.query_row("SELECT COUNT(*) FROM docs", [], |row| row.get(0))
        .unwrap()
}

fn chunk_contains(path: &Path, doc_path: &str, needle: &str) -> bool {
    let Ok(conn) = open_reader(path) else {
        return false;
    };
    conn.query_row(
        "SELECT text FROM chunks WHERE doc_id = (SELECT id FROM docs WHERE path = ?)",
        [doc_path],
        |row| row.get::<_, String>(0),
    )
    .is_ok_and(|text| text.contains(needle))
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if pred() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out after {timeout:?}");
}

#[test]
fn watcher_picks_up_edits_adds_and_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let data = dir.path().join("data");
    fs::create_dir_all(&vault).unwrap();
    fs::create_dir_all(&data).unwrap();
    write(&vault.join("note.md"), "# Note\n\nhello\n");
    let config = config::parse(&format!(
        r#"
vault = "{0}"
data_dir = "{1}"
[[sources]]
name = "vault"
path = "{0}"
glob = "**/*.md"
scope = "global"
read_only = false
"#,
        vault.display(),
        data.display()
    ))
    .unwrap();

    run(&config).unwrap();
    assert_eq!(count_docs(&config.index_db()), 1);

    let writer = Writer::open(&config).unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    thread::scope(|scope| {
        let (stop_tx, stop_rx) = mpsc::channel();
        let _stop = StopOnDrop(stop_tx);
        scope.spawn(|| {
            let stop_rx = stop_rx;
            watch_with::<PollWatcher>(
                &config,
                &writer,
                &stop_rx,
                NotifyConfig::default()
                    .with_poll_interval(Duration::from_millis(100))
                    .with_compare_contents(true),
                Duration::from_millis(80),
                Some(ready_tx),
                None,
            )
            .unwrap();
        });
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("watcher started");

        write(&vault.join("note.md"), "# Note\n\nedited\n");
        wait_until(Duration::from_secs(8), || {
            chunk_contains(&config.index_db(), "vault/note.md", "edited")
        });

        write(&vault.join("added.md"), "# Added\n\nnew file\n");
        wait_until(Duration::from_secs(8), || {
            count_docs(&config.index_db()) == 2
        });

        fs::remove_file(vault.join("added.md")).unwrap();
        wait_until(Duration::from_secs(8), || {
            count_docs(&config.index_db()) == 1
        });
    });
}

fn two_source_config(dir: &Path) -> (Config, PathBuf) {
    let vault = dir.join("vault");
    let data = dir.join("data");
    fs::create_dir_all(&vault).unwrap();
    fs::create_dir_all(&data).unwrap();
    let missing = dir.join("unmounted");
    let config = config::parse(&format!(
        r#"
vault = "{0}"
data_dir = "{1}"
[[sources]]
name = "vault"
path = "{0}"
glob = "**/*.md"
scope = "global"
read_only = false
[[sources]]
name = "other"
path = "{2}"
glob = "**/*.md"
scope = "global"
read_only = true
"#,
        vault.display(),
        data.display(),
        missing.display()
    ))
    .unwrap();
    (config, vault)
}

fn run_watcher(config: &Config, writer: &Writer, body: impl FnOnce()) {
    run_watcher_as::<PollWatcher>(config, writer, body);
}

fn run_watcher_as<W: Watcher + 'static>(config: &Config, writer: &Writer, body: impl FnOnce()) {
    let (ready_tx, ready_rx) = mpsc::channel();
    thread::scope(|scope| {
        let (stop_tx, stop_rx) = mpsc::channel();
        let _stop = StopOnDrop(stop_tx);
        scope.spawn(|| {
            let stop_rx = stop_rx;
            watch_with::<W>(
                config,
                writer,
                &stop_rx,
                NotifyConfig::default().with_poll_interval(Duration::from_millis(100)),
                Duration::from_millis(80),
                Some(ready_tx),
                Some(&Arc::new(AtomicBool::new(false))),
            )
            .unwrap();
        });
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("watcher started");
        body();
    });
}

#[test]
fn a_missing_source_does_not_stop_edits_in_another() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    write(&vault.join("first.md"), "# First\n\nfirstpassword\n");
    let writer = Writer::open(&config).unwrap();
    run_watcher(&config, &writer, || {
        // The server starts in full mode, and that pass must not stop at the missing source
        wait_until(Duration::from_secs(8), || {
            chunk_contains(&config.index_db(), "vault/first.md", "firstpassword")
        });
        write(&vault.join("note.md"), "# Note\n\nstill indexed\n");
        wait_until(Duration::from_secs(8), || {
            chunk_contains(&config.index_db(), "vault/note.md", "still indexed")
        });
    });
}

#[test]
fn a_missing_source_files_the_inbox_and_the_pass_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    write(&vault.join("first.md"), "# First\n\nfirstword\n");
    write(&vault.join("inbox/cap.md"), "# Cap\n\ncapword\n");

    let writer = Writer::open(&config).unwrap();
    let stats = ingest::ingest(&config, &writer).unwrap();
    assert!(stats.upserted >= 1, "{stats:?}");
    // The pass filed the capture and indexed the first source despite the missing one
    assert!(!vault.join("inbox/cap.md").exists());
    assert!(chunk_contains(
        &config.index_db(),
        "vault/first.md",
        "firstword"
    ));
    let (jobs, degraded) = writer.jobs().snapshot(clock::now_secs());
    assert!(degraded);
    assert!(jobs["ingest"].last_ok.is_some());
    assert_eq!(jobs["ingest"].missing.len(), 1, "{jobs:?}");
    assert!(jobs["ingest"].missing[0].starts_with("other: "));

    write(&vault.join("inbox/two.md"), "# Two\n\ntwoword\n");
    let edited = vault.join("first.md");
    write(&edited, "# First\n\nsecondword\n");
    ingest::ingest_paths(&config, &writer, &[edited]).unwrap();
    assert!(chunk_contains(
        &config.index_db(),
        "vault/first.md",
        "secondword"
    ));
    assert!(!vault.join("inbox/two.md").exists());
}

#[cfg(unix)]
#[test]
fn only_the_unreadable_path_is_retried_after_a_full_pass() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    fs::create_dir_all(dir.path().join("unmounted")).unwrap();
    write(&vault.join("fine.md"), "# Fine\n\nfineword\n");
    let locked = vault.join("locked.md");
    write(&locked, "# Locked\n\nlockedword\n");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&locked).is_ok() {
        // Running as root, so the mode does not block the read
        return;
    }

    let err = ingest::run(&config).unwrap_err();
    assert!(chunk_contains(
        &config.index_db(),
        "vault/fine.md",
        "fineword"
    ));
    match retry_set(&err, Changed::All) {
        Changed::Paths(paths) => {
            assert_eq!(paths.into_iter().collect::<Vec<_>>(), vec![locked]);
        }
        Changed::All => panic!("a full walk would repeat"),
    }
}

#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_read_retries_and_does_not_hold_back_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    fs::create_dir_all(dir.path().join("unmounted")).unwrap();
    let writer = Writer::open(&config).unwrap();
    run_watcher(&config, &writer, || {
        // Locked before it enters the vault, so a pass never reads it first
        let outside = dir.path().join("locked.md");
        write(&outside, "# Locked\n\nlockedword\n");
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o000)).unwrap();
        let locked = vault.join("locked.md");
        fs::rename(&outside, &locked).unwrap();
        if fs::read(&locked).is_ok() {
            // Running as root, so the mode does not block the read
            return;
        }
        write(&vault.join("fine.md"), "# Fine\n\nfineword\n");
        wait_until(Duration::from_secs(8), || {
            chunk_contains(&config.index_db(), "vault/fine.md", "fineword")
        });
        assert!(!chunk_contains(
            &config.index_db(),
            "vault/locked.md",
            "lockedword"
        ));

        fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).unwrap();
        wait_until(Duration::from_secs(8), || {
            chunk_contains(&config.index_db(), "vault/locked.md", "lockedword")
        });
    });
}

#[test]
fn one_event_for_a_folder_deletes_the_docs_of_files_removed_inside() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    fs::create_dir_all(dir.path().join("unmounted")).unwrap();
    write(&vault.join("sub/a.md"), "# A\n\nalpha\n");
    write(&vault.join("sub/b.md"), "# B\n\nbeta\n");
    write(&vault.join("keep.md"), "# Keep\n\nkeep\n");
    run(&config).unwrap();
    assert_eq!(count_docs(&config.index_db()), 3);

    fs::remove_file(vault.join("sub/a.md")).unwrap();
    fs::remove_file(vault.join("sub/b.md")).unwrap();
    let writer = Writer::open(&config).unwrap();
    ingest::ingest_paths(&config, &writer, &[vault.join("sub")]).unwrap();
    assert_eq!(count_docs(&config.index_db()), 1);
}

#[test]
fn a_source_that_appears_after_the_start_is_indexed_within_the_debounce() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    write(&vault.join("first.md"), "# First\n\nfirstword\n");
    let late = dir.path().join("unmounted");
    let writer = Writer::open(&config).unwrap();
    run_watcher(&config, &writer, || {
        write(&late.join("back.md"), "# Back\n\nreturnedword\n");
        wait_until(Duration::from_secs(8), || {
            chunk_contains(&config.index_db(), "other/back.md", "returnedword")
        });
        write(&late.join("more.md"), "# More\n\nwatchedword\n");
        wait_until(Duration::from_secs(8), || {
            chunk_contains(&config.index_db(), "other/more.md", "watchedword")
        });
    });
    let (jobs, _) = writer.jobs().snapshot(clock::now_secs());
    assert!(jobs["ingest"].missing.is_empty(), "{jobs:?}");
}

#[test]
fn session_rows_stay_when_the_archive_root_does_not_answer_on_a_full_pass() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    write(&vault.join("first.md"), "# First\n\nfirstword\n");
    let raw = config.raw_dir();
    write(
        &raw.join("claude/2026-11/s.md"),
        "# Session\n\nsessionword\n",
    );
    run(&config).unwrap();
    let path = "sessions/claude/2026-11/s.md";
    assert!(chunk_contains(&config.index_db(), path, "sessionword"));

    // The probe finds no entry in the archive root, as when it times out under load
    let away = dir.path().join("data/raw.away");
    fs::rename(&raw, &away).unwrap();
    fs::create_dir(&raw).unwrap();
    let writer = Writer::open(&config).unwrap();
    ingest::ingest(&config, &writer).unwrap();
    assert!(
        chunk_contains(&config.index_db(), path, "sessionword"),
        "a full pass that did not walk the archive deleted its rows"
    );

    fs::remove_dir(&raw).unwrap();
    fs::rename(&away, &raw).unwrap();
    ingest::ingest(&config, &writer).unwrap();
    assert!(chunk_contains(&config.index_db(), path, "sessionword"));
    assert_eq!(count_docs(&config.index_db()), 2);
}

#[test]
fn a_full_pass_records_the_files_it_walked_per_source() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    write(&vault.join("a.md"), "# A\n\naword\n");
    write(&vault.join("sub/b.md"), "# B\n\nbword\n");
    let writer = Writer::open(&config).unwrap();
    ingest::ingest(&config, &writer).unwrap();
    let walked = writer.jobs().walked();
    assert_eq!(walked.get("vault"), Some(&2), "{walked:?}");
    assert!(
        !walked.contains_key("other"),
        "a source the pass did not walk has no count: {walked:?}"
    );
}

#[test]
fn an_empty_source_root_keeps_its_docs_on_a_full_pass() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    write(&vault.join("first.md"), "# First\n\nfirstword\n");
    let other = dir.path().join("unmounted");
    write(&other.join("kept.md"), "# Kept\n\nkeptword\n");
    run(&config).unwrap();
    assert!(chunk_contains(
        &config.index_db(),
        "other/kept.md",
        "keptword"
    ));

    // The mount point is empty while the mount is away
    fs::remove_file(other.join("kept.md")).unwrap();
    let writer = Writer::open(&config).unwrap();
    ingest::ingest(&config, &writer).unwrap();
    ingest::ingest_paths(&config, &writer, slice::from_ref(&other)).unwrap();
    assert!(chunk_contains(
        &config.index_db(),
        "other/kept.md",
        "keptword"
    ));
    let (jobs, _) = writer.jobs().snapshot(clock::now_secs());
    assert_eq!(jobs["ingest"].missing.len(), 1, "{jobs:?}");
    assert!(jobs["ingest"].missing[0].starts_with("other: "), "{jobs:?}");
}

#[test]
fn a_mount_point_holding_only_ds_store_keeps_its_docs() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    write(&vault.join("first.md"), "# First\n\nfirstword\n");
    let other = dir.path().join("unmounted");
    write(&other.join("kept.md"), "# Kept\n\nkeptword\n");
    run(&config).unwrap();

    // Finder leaves `.DS_Store` in the mount point while the mount is away
    fs::remove_file(other.join("kept.md")).unwrap();
    write(&other.join(".DS_Store"), "junk");
    let writer = Writer::open(&config).unwrap();
    ingest::ingest(&config, &writer).unwrap();
    assert!(chunk_contains(
        &config.index_db(),
        "other/kept.md",
        "keptword"
    ));
    let (jobs, _) = writer.jobs().snapshot(clock::now_secs());
    assert_eq!(jobs["ingest"].missing.len(), 1, "{jobs:?}");
}

#[test]
fn an_empty_root_with_no_docs_is_not_missing_and_a_root_that_does_not_exist_is() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _vault) = two_source_config(dir.path());
    let writer = Writer::open(&config).unwrap();

    // A fresh install: the vault is empty and the other root does not exist yet
    ingest::ingest(&config, &writer).unwrap();
    let (jobs, degraded) = writer.jobs().snapshot(clock::now_secs());
    assert_eq!(jobs["ingest"].missing.len(), 1, "{jobs:?}");
    assert!(jobs["ingest"].missing[0].starts_with("other: "), "{jobs:?}");
    assert!(degraded);

    fs::create_dir(dir.path().join("unmounted")).unwrap();
    ingest::ingest(&config, &writer).unwrap();
    let (jobs, degraded) = writer.jobs().snapshot(clock::now_secs());
    assert!(jobs["ingest"].missing.is_empty(), "{jobs:?}");
    assert!(!degraded, "{jobs:?}");
}

#[test]
fn a_hung_source_never_stops_the_vault_or_the_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    let hung = dir.path().join("unmounted");
    write(&hung.join("kept.md"), "# Kept\n\nkeptword\n");
    write(&vault.join("first.md"), "# First\n\nfirstword\n");
    let _stall = stall::root(&hung);
    let writer = Writer::open(&config).unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    thread::scope(|scope| {
        let (stop_tx, stop_rx) = mpsc::channel();
        let stop = StopOnDrop(stop_tx);
        let handle = scope.spawn(|| {
            let stop_rx = stop_rx;
            watch_with::<PollWatcher>(
                &config,
                &writer,
                &stop_rx,
                NotifyConfig::default().with_poll_interval(Duration::from_millis(100)),
                Duration::from_millis(80),
                Some(ready_tx),
                Some(&Arc::new(AtomicBool::new(false))),
            )
            .unwrap();
        });
        ready_rx.recv_timeout(NO_WAIT).expect("watcher started");
        wait_until(Duration::from_secs(8), || {
            chunk_contains(&config.index_db(), "vault/first.md", "firstword")
        });
        write(&vault.join("note.md"), "# Note\n\nstillword\n");
        wait_until(Duration::from_secs(8), || {
            chunk_contains(&config.index_db(), "vault/note.md", "stillword")
        });

        let start = Instant::now();
        drop(stop);
        handle.join().unwrap();
        assert!(start.elapsed() < NO_WAIT, "{:?}", start.elapsed());
    });
}

static SILENT_WATCHES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static SILENT_UNWATCHES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn calls(list: &Mutex<Vec<PathBuf>>, path: &Path) -> usize {
    list.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|seen| *seen == path)
        .count()
}

/// Watches nothing and sends no event, like an inotify watch that a remount left behind
struct Silent {
    _handler: Box<dyn notify::EventHandler>,
}

impl Watcher for Silent {
    fn new<F: notify::EventHandler>(handler: F, _: NotifyConfig) -> notify::Result<Self> {
        Ok(Self {
            _handler: Box::new(handler),
        })
    }

    fn watch(&mut self, path: &Path, _: RecursiveMode) -> notify::Result<()> {
        SILENT_WATCHES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(path.to_path_buf());
        Ok(())
    }

    fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        SILENT_UNWATCHES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(path.to_path_buf());
        Ok(())
    }

    fn kind() -> notify::WatcherKind {
        notify::WatcherKind::NullWatcher
    }
}

static ERRING_WATCHES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static ERRING_ONCE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Sends one watcher error on the first watch of each root in `ERRING_ONCE`, like a dropped mount
struct Erring {
    handler: Box<dyn notify::EventHandler>,
}

impl Watcher for Erring {
    fn new<F: notify::EventHandler>(handler: F, _: NotifyConfig) -> notify::Result<Self> {
        Ok(Self {
            handler: Box::new(handler),
        })
    }

    fn watch(&mut self, path: &Path, _: RecursiveMode) -> notify::Result<()> {
        ERRING_WATCHES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(path.to_path_buf());
        let mut once = ERRING_ONCE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(at) = once.iter().position(|root| root == path) {
            once.remove(at);
            self.handler
                .handle_event(Err(notify::Error::generic("mount dropped")));
        }
        Ok(())
    }

    fn unwatch(&mut self, _: &Path) -> notify::Result<()> {
        Ok(())
    }

    fn kind() -> notify::WatcherKind {
        notify::WatcherKind::NullWatcher
    }
}

/// Reports a change only under a root it watches at that moment, like inotify
struct Tracking {
    handler: Handler,
    roots: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}

type Handler = Arc<Mutex<Box<dyn notify::EventHandler>>>;

/// The handler of each root a `Tracking` watches, so a test can send errors from outside the lane
static TRACKING_HANDLERS: Mutex<Vec<(PathBuf, Handler)>> = Mutex::new(Vec::new());

fn tracking_dirs(path: &Path, into: &mut Vec<PathBuf>) {
    into.push(path.to_path_buf());
    for entry in fs::read_dir(path).into_iter().flatten().flatten() {
        if entry.path().is_dir() {
            tracking_dirs(&entry.path(), into);
        }
    }
}

impl Tracking {
    fn changed(&mut self, file: &Path) {
        if file
            .parent()
            .is_some_and(|dir| self.dirs.iter().any(|d| d == dir))
        {
            self.handler
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .handle_event(Ok(notify::Event::new(notify::EventKind::Modify(
                    ModifyKind::Any,
                ))
                .add_path(file.to_path_buf())));
        }
    }
}

impl Watcher for Tracking {
    fn new<F: notify::EventHandler>(handler: F, _: NotifyConfig) -> notify::Result<Self> {
        Ok(Self {
            handler: Arc::new(Mutex::new(Box::new(handler))),
            roots: Vec::new(),
            dirs: Vec::new(),
        })
    }

    fn watch(&mut self, path: &Path, _: RecursiveMode) -> notify::Result<()> {
        self.roots.push(path.to_path_buf());
        tracking_dirs(path, &mut self.dirs);
        TRACKING_HANDLERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((path.to_path_buf(), Arc::clone(&self.handler)));
        Ok(())
    }

    fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        self.roots.retain(|root| root != path);
        self.dirs.retain(|dir| !dir.starts_with(path));
        Ok(())
    }

    fn kind() -> notify::WatcherKind {
        notify::WatcherKind::NullWatcher
    }
}

#[test]
fn a_lane_whose_watcher_errors_watches_its_root_again_after_the_next_probe() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    write(&vault.join("first.md"), "# First\n\nfirstword\n");
    let root = dir.path().join("unmounted");
    write(&root.join("a.md"), "# A\n\nalphaword\n");
    ERRING_ONCE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(root.clone());
    let writer = Writer::open(&config).unwrap();
    run_watcher_as::<Erring>(&config, &writer, || {
        wait_until(Duration::from_secs(8), || {
            calls(&ERRING_WATCHES, &root) == 2
        });
        wait_until(Duration::from_secs(8), || {
            chunk_contains(&config.index_db(), "other/a.md", "alphaword")
        });
    });
    assert_eq!(calls(&ERRING_WATCHES, &root), 2);
}

#[test]
fn an_error_that_repeats_for_minutes_walks_a_source_a_few_times() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _) = two_source_config(dir.path());
    let root = dir.path().join("unmounted");
    write(&root.join("a.md"), "# A\n\nalphaword\n");
    let writer = Writer::open(&config).unwrap();
    let source = config
        .indexed_sources()
        .into_iter()
        .find(|source| source.path == root)
        .unwrap();
    let scope = ingest::Lane {
        sources: vec![source.name.clone()],
        inbox: false,
        present: Vec::new(),
    };
    let mut lane = Lane::<Silent>::start(
        scope,
        vec![source],
        NotifyConfig::default(),
        Changed::default(),
    )
    .unwrap();
    let mut walks = 0;
    for _ in 0..60 {
        // One tick stands for 5 s of a real lane, so 60 ticks cover 5 minutes
        lane.lost_at = lane
            .lost_at
            .and_then(|at| at.checked_sub(Duration::from_secs(5)));
        lane.lose_watches(&writer, notify::Error::generic("watch limit"));
        lane.check_roots();
        if !lane.changed.is_empty() {
            lane.changed = Changed::default();
            walks += 1;
        }
    }
    assert!(walks <= 4, "{walks} walks");
    assert_eq!(lane.watched.len(), 1);
}

#[test]
fn a_file_written_while_the_watcher_error_repeats_reaches_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _) = two_source_config(dir.path());
    let root = dir.path().join("unmounted");
    write(&root.join("a.md"), "# A\n\nalphaword\n");
    let writer = Writer::open(&config).unwrap();
    let source = config
        .indexed_sources()
        .into_iter()
        .find(|source| source.path == root)
        .unwrap();
    let scope = ingest::Lane {
        sources: vec![source.name.clone()],
        inbox: false,
        present: Vec::new(),
    };
    let mut lane = Lane::<Tracking>::start(
        scope,
        vec![source],
        NotifyConfig::default(),
        Changed::default(),
    )
    .unwrap();
    lane.lose_watches(&writer, notify::Error::generic("watch limit"));
    lane.check_roots();
    lane.changed = Changed::default();
    lane.lost_at = lane
        .lost_at
        .and_then(|at| at.checked_sub(DROP_AFTER + Duration::from_secs(1)));
    lane.lose_watches(&writer, notify::Error::generic("watch limit"));

    write(&root.join("b.md"), "# B\n\nbetaword\n");
    lane.watcher.changed(&root.join("b.md"));
    lane.check_roots();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(8)
        && !chunk_contains(&config.index_db(), "other/b.md", "betaword")
    {
        if let Ok(Ok(event)) = lane.events.recv_timeout(Duration::from_millis(100)) {
            lane.changed.add(event);
        }
        if !lane.changed.is_empty() {
            let taken = mem::take(&mut lane.changed);
            lane.pass(&config, &writer, taken);
        }
    }
    assert!(chunk_contains(&config.index_db(), "other/b.md", "betaword"));
}

fn tracking_lane(config: &Config, root: &Path) -> Lane<Tracking> {
    let source = config
        .indexed_sources()
        .into_iter()
        .find(|source| source.path == root)
        .unwrap();
    let scope = ingest::Lane {
        sources: vec![source.name.clone()],
        inbox: false,
        present: Vec::new(),
    };
    Lane::<Tracking>::start(
        scope,
        vec![source],
        NotifyConfig::default(),
        Changed::default(),
    )
    .unwrap()
}

#[test]
fn a_repeat_error_for_a_new_directory_watches_it_and_indexes_its_files() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _) = two_source_config(dir.path());
    let root = dir.path().join("unmounted");
    write(&root.join("a.md"), "# A\n\nalphaword\n");
    let writer = Writer::open(&config).unwrap();
    let mut lane = tracking_lane(&config, &root);
    lane.lose_watches(&writer, notify::Error::generic("watch limit"));
    lane.check_roots();
    lane.changed = Changed::default();
    lane.lost_at = lane
        .lost_at
        .and_then(|at| at.checked_sub(DROP_AFTER + Duration::from_secs(1)));

    let sub = root.join("sub");
    write(&sub.join("c.md"), "# C\n\ngammaword\n");
    lane.lose_watches(
        &writer,
        notify::Error::generic("watch limit").add_path(sub.clone()),
    );
    write(&sub.join("d.md"), "# D\n\ndeltaword\n");
    lane.watcher.changed(&sub.join("d.md"));
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(8)
        && !chunk_contains(&config.index_db(), "other/sub/d.md", "deltaword")
    {
        if let Ok(Ok(event)) = lane.events.recv_timeout(Duration::from_millis(100)) {
            lane.changed.add(event);
        }
        if !lane.changed.is_empty() {
            let taken = mem::take(&mut lane.changed);
            lane.pass(&config, &writer, taken);
        }
    }
    assert!(chunk_contains(
        &config.index_db(),
        "other/sub/d.md",
        "deltaword"
    ));
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Local,
    External,
}

fn probes_after_two_ticks(kind: Kind) -> bool {
    let dir = tempfile::tempdir().unwrap();
    let (config, _) = two_source_config(dir.path());
    let root = dir.path().join("unmounted");
    write(&root.join("a.md"), "# A\n\nalphaword\n");
    let source = config
        .indexed_sources()
        .into_iter()
        .find(|source| source.path == root)
        .unwrap();
    let scope = ingest::Lane {
        sources: vec![source.name.clone()],
        inbox: kind == Kind::Local,
        present: Vec::new(),
    };
    let mut lane = Lane::<Tracking>::start(
        scope,
        vec![source],
        NotifyConfig::default(),
        Changed::default(),
    )
    .unwrap();
    lane.check_roots();
    let first = lane.probed.unwrap();
    thread::sleep(Duration::from_millis(20));
    lane.check_roots();
    lane.probed.unwrap() != first
}

#[test]
fn a_vault_root_removed_inside_the_probe_window_keeps_its_docs() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    write(&vault.join("first.md"), "# First\n\nfirstword\n");
    run(&config).unwrap();
    assert_eq!(count_docs(&config.index_db()), 1);
    let writer = Writer::open(&config).unwrap();
    let source = config
        .indexed_sources()
        .into_iter()
        .find(|source| source.path == vault)
        .unwrap();
    let scope = ingest::Lane {
        sources: vec![source.name.clone()],
        inbox: true,
        present: Vec::new(),
    };
    let mut lane = Lane::<Tracking>::start(
        scope,
        vec![source],
        NotifyConfig::default(),
        Changed::default(),
    )
    .unwrap();
    lane.check_roots();
    assert_eq!(lane.scope.present, ["vault"]);

    fs::remove_dir_all(&vault).unwrap();
    // The second tick is inside the 10 s window, so no probe is due
    lane.check_roots();
    lane.changed.add_path(vault);
    lane.passes(&config, &writer, Duration::from_millis(80));
    assert_eq!(count_docs(&config.index_db()), 1);
}

#[test]
fn the_local_lane_probes_its_roots_every_10_s_and_an_external_lane_on_every_tick() {
    assert!(!probes_after_two_ticks(Kind::Local));
    assert!(probes_after_two_ticks(Kind::External));
}

fn send(handler: &Handler, kind: EventKind, path: &Path) {
    handler
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .handle_event(Ok(notify::Event::new(kind).add_path(path.to_path_buf())));
}

#[test]
fn open_events_start_no_pass_and_a_close_after_a_write_indexes_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _) = two_source_config(dir.path());
    let root = dir.path().join("unmounted");
    write(&root.join("a.md"), "# A\n\nalphaword\n");
    let writer = Writer::open(&config).unwrap();
    let mut lane = tracking_lane(&config, &root);
    let handler = TRACKING_HANDLERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .rev()
        .find(|(path, _)| *path == root)
        .map(|(_, handler)| Arc::clone(handler))
        .unwrap();
    thread::scope(|scope| {
        let (stop_tx, stop_rx) = mpsc::channel();
        let _stop = StopOnDrop(stop_tx);
        scope.spawn(|| {
            let stop_rx = stop_rx;
            lane.run(
                &config,
                &writer,
                &stop_rx,
                Duration::from_millis(80),
                &|| false,
            )
            .unwrap();
        });
        let file = root.join("a.md");
        write(&file, "# A\n\nbetaword\n");
        let open = EventKind::Access(AccessKind::Open(AccessMode::Read));
        for _ in 0..5 {
            send(&handler, open, &file);
            send(&handler, open, &root);
            send(
                &handler,
                EventKind::Access(AccessKind::Close(AccessMode::Read)),
                &file,
            );
            thread::sleep(Duration::from_millis(200));
        }
        assert!(!chunk_contains(
            &config.index_db(),
            "other/a.md",
            "betaword"
        ));

        send(
            &handler,
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            &file,
        );
        wait_until(Duration::from_secs(8), || {
            chunk_contains(&config.index_db(), "other/a.md", "betaword")
        });
    });
}

#[cfg(target_os = "linux")]
#[test]
fn reading_every_file_and_listing_the_root_of_an_unchanged_source_queues_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _) = two_source_config(dir.path());
    let root = dir.path().join("unmounted");
    write(&root.join("a.md"), "# A\n\nalphaword\n");
    write(&root.join("sub/b.md"), "# B\n\nbetaword\n");
    let source = config
        .indexed_sources()
        .into_iter()
        .find(|source| source.path == root)
        .unwrap();
    let scope = ingest::Lane {
        sources: vec![source.name.clone()],
        inbox: false,
        present: Vec::new(),
    };
    let mut lane = Lane::<RecommendedWatcher>::start(
        scope,
        vec![source],
        NotifyConfig::default(),
        Changed::default(),
    )
    .unwrap();
    for entry in [root.join("a.md"), root.join("sub/b.md")] {
        fs::read(entry).unwrap();
    }
    fs::read_dir(&root).unwrap().for_each(drop);
    fs::read_dir(root.join("sub")).unwrap().for_each(drop);

    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(1) {
        if let Ok(Ok(event)) = lane.events.recv_timeout(Duration::from_millis(100)) {
            lane.changed.add(event);
        }
    }
    assert!(lane.changed.is_empty());
}

#[test]
fn an_error_storm_does_not_stop_the_ticks() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _) = two_source_config(dir.path());
    let root = dir.path().join("unmounted");
    write(&root.join("a.md"), "# A\n\nalphaword\n");
    let writer = Writer::open(&config).unwrap();
    let mut lane = tracking_lane(&config, &root);
    let handler = TRACKING_HANDLERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .rev()
        .find(|(path, _)| *path == root)
        .map(|(_, handler)| Arc::clone(handler))
        .unwrap();
    thread::scope(|scope| {
        let (stop_tx, stop_rx) = mpsc::channel();
        let _stop = StopOnDrop(stop_tx);
        let storm = Arc::new(AtomicBool::new(true));
        let _end = {
            let storm = Arc::clone(&storm);
            scope.spawn(move || {
                let start = Instant::now();
                while storm.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(3) {
                    handler
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .handle_event(Err(notify::Error::generic("watch limit")));
                    thread::sleep(Duration::from_millis(10));
                }
            })
        };
        scope.spawn(|| {
            let stop_rx = stop_rx;
            lane.run(
                &config,
                &writer,
                &stop_rx,
                Duration::from_millis(80),
                &|| false,
            )
            .unwrap();
        });
        write(&root.join("b.md"), "# B\n\nbetaword\n");
        // The Tracking watcher is inside the lane, so the file is found by the walk after the
        // first drop, which only a tick can run
        wait_until(Duration::from_secs(2), || {
            chunk_contains(&config.index_db(), "other/b.md", "betaword")
        });
        assert!(chunk_contains(&config.index_db(), "other/b.md", "betaword"));
        storm.store(false, Ordering::SeqCst);
    });
}

#[test]
fn a_root_that_stays_away_after_a_repeated_drop_is_walked_when_it_returns() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _) = two_source_config(dir.path());
    let root = dir.path().join("unmounted");
    write(&root.join("a.md"), "# A\n\nalphaword\n");
    let writer = Writer::open(&config).unwrap();
    let source = config
        .indexed_sources()
        .into_iter()
        .find(|source| source.path == root)
        .unwrap();
    let scope = ingest::Lane {
        sources: vec![source.name.clone()],
        inbox: false,
        present: Vec::new(),
    };
    let mut lane = Lane::<Silent>::start(
        scope,
        vec![source],
        NotifyConfig::default(),
        Changed::default(),
    )
    .unwrap();
    lane.lose_watches(&writer, notify::Error::generic("watch limit"));
    lane.check_roots();
    lane.changed = Changed::default();
    lane.lost_at = lane
        .lost_at
        .and_then(|at| at.checked_sub(DROP_AFTER + Duration::from_secs(1)));
    lane.lose_watches(&writer, notify::Error::generic("watch limit"));

    let away = dir.path().join("away");
    fs::rename(&root, &away).unwrap();
    lane.check_roots();
    fs::rename(&away, &root).unwrap();
    lane.check_roots();
    assert!(!lane.changed.is_empty(), "the returned root was not walked");
}

#[test]
fn an_external_lane_indexes_once_the_first_ingest_ends_while_the_vault_lane_is_stuck() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    let root = dir.path().join("unmounted");
    write(&root.join("a.md"), "# A\n\nalphaword\n");
    BLOCKED_WATCHES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(vault.clone());
    let writer = Writer::open(&config).unwrap();
    let indexing = Arc::new(AtomicBool::new(true));
    thread::scope(|scope| {
        let (stop_tx, stop_rx) = mpsc::channel();
        let _stop = StopOnDrop(stop_tx);
        // Drops before `_stop`, so the vault lane leaves its watch and sees the stop
        let _unblock = Unblock(vault);
        scope.spawn(|| {
            let stop_rx = stop_rx;
            watch_with::<Blocking>(
                &config,
                &writer,
                &stop_rx,
                NotifyConfig::default().with_poll_interval(Duration::from_millis(100)),
                Duration::from_millis(80),
                None,
                Some(&indexing),
            )
            .unwrap();
        });
        thread::sleep(Duration::from_millis(500));
        assert!(!chunk_contains(
            &config.index_db(),
            "other/a.md",
            "alphaword"
        ));
        indexing.store(false, Ordering::SeqCst);
        wait_until(Duration::from_secs(8), || {
            chunk_contains(&config.index_db(), "other/a.md", "alphaword")
        });
    });
}

static BLOCKED_WATCHES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Lets every `watch` of the root go on once the test ends
struct Unblock(PathBuf);

impl Drop for Unblock {
    fn drop(&mut self) {
        BLOCKED_WATCHES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|path| path != &self.0);
    }
}

/// A poll watcher whose `watch` of a blocked root sleeps, like an inotify add on a hung mount
struct Blocking(PollWatcher);

impl Watcher for Blocking {
    fn new<F: notify::EventHandler>(handler: F, config: NotifyConfig) -> notify::Result<Self> {
        PollWatcher::new(handler, config).map(Self)
    }

    fn watch(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
        let start = Instant::now();
        while start.elapsed() < BLOCKED
            && BLOCKED_WATCHES
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|blocked| blocked == path)
        {
            thread::sleep(Duration::from_millis(20));
        }
        self.0.watch(path, mode)
    }

    fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        self.0.unwatch(path)
    }

    fn kind() -> notify::WatcherKind {
        PollWatcher::kind()
    }
}

#[test]
fn a_watch_that_blocks_never_stops_the_vault_or_the_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    let root = dir.path().join("unmounted");
    write(&root.join("kept.md"), "# Kept\n\nkeptword\n");
    BLOCKED_WATCHES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(root.clone());
    let writer = Writer::open(&config).unwrap();
    // Declared after the writer, so it drops first and the blocked watch ends before the writer joins
    let _unblock = Unblock(root);
    let (ready_tx, ready_rx) = mpsc::channel();
    thread::scope(|scope| {
        let (stop_tx, stop_rx) = mpsc::channel();
        let stop = StopOnDrop(stop_tx);
        let handle = scope.spawn(|| {
            let stop_rx = stop_rx;
            watch_with::<Blocking>(
                &config,
                &writer,
                &stop_rx,
                NotifyConfig::default().with_poll_interval(Duration::from_millis(100)),
                Duration::from_millis(80),
                Some(ready_tx),
                Some(&Arc::new(AtomicBool::new(false))),
            )
            .unwrap();
        });
        ready_rx.recv_timeout(NO_WAIT).expect("watcher started");
        write(&vault.join("note.md"), "# Note\n\nstillword\n");
        wait_until(NO_WAIT, || {
            chunk_contains(&config.index_db(), "vault/note.md", "stillword")
        });

        let start = Instant::now();
        drop(stop);
        handle.join().unwrap();
        assert!(start.elapsed() < NO_WAIT, "{:?}", start.elapsed());
    });
}

#[test]
fn an_edit_in_a_source_that_answers_late_is_indexed_on_a_retry() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _vault) = two_source_config(dir.path());
    let root = dir.path().join("unmounted");
    let note = root.join("a.md");
    write(&note, "# A\n\nfirstword\n");
    run(&config).unwrap();

    // The tick's probe answered in time, and the pass's probe takes longer than the wait
    write(&note, "# A\n\nsecondword\n");
    let _slow = stall::slow(
        &root,
        vec![WAIT + Duration::from_millis(500), Duration::ZERO],
    );
    let writer = Writer::open(&config).unwrap();
    let lane = ingest::Lane {
        sources: vec!["other".into()],
        inbox: false,
        present: Vec::new(),
    };
    let deferred =
        ingest::ingest_lane(&config, &writer, &lane, Some(slice::from_ref(&note))).unwrap();
    assert_eq!(deferred, vec![note]);
    assert!(!chunk_contains(
        &config.index_db(),
        "other/a.md",
        "secondword"
    ));

    let mut retry = deferred;
    wait_until(Duration::from_secs(8), || {
        retry = ingest::ingest_lane(&config, &writer, &lane, Some(&retry)).unwrap();
        chunk_contains(&config.index_db(), "other/a.md", "secondword")
    });
    assert!(retry.is_empty(), "{retry:?}");
}

#[test]
fn a_source_that_answers_around_the_wait_stays_watched_past_the_drop_time() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    write(&vault.join("first.md"), "# First\n\nfirstword\n");
    let root = dir.path().join("unmounted");
    write(&root.join("a.md"), "# A\n\nalphaword\n");
    let writer = Writer::open(&config).unwrap();
    let _slow = stall::slow(
        &root,
        vec![Duration::from_millis(900), Duration::from_millis(1100)],
    );
    let mut lane = tracking_lane(&config, &root);
    // The real drop time is 30 s, and a shorter one runs the same check in a few seconds
    lane.drop_after = Duration::from_millis(1500);
    lane.changed = Changed::All;
    lane.passes(&config, &writer, Duration::from_millis(80));
    let start = Instant::now();
    while start.elapsed() < lane.drop_after + Duration::from_millis(700) {
        lane.check_roots();
    }
    // One watch at start, no drop, so no re-watch and no walk of the whole source after it
    assert_eq!(lane.watched.len(), 1);
    assert_eq!(lane.unwatched.len(), 0);
    assert!(lane.changed.is_empty());
    assert!(chunk_contains(
        &config.index_db(),
        "other/a.md",
        "alphaword"
    ));
}

#[test]
fn a_root_swapped_between_ticks_is_watched_again_and_walked() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    write(&vault.join("first.md"), "# First\n\nfirstword\n");
    let root = dir.path().join("unmounted");
    write(&root.join("a.md"), "# A\n\nalphaword\n");
    let writer = Writer::open(&config).unwrap();
    run_watcher_as::<Silent>(&config, &writer, || {
        wait_until(Duration::from_secs(8), || {
            chunk_contains(&config.index_db(), "other/a.md", "alphaword")
        });
        // A remount puts a new root at the same path, and the old watch never fires again
        let fresh = dir.path().join("fresh");
        write(&fresh.join("b.md"), "# B\n\nbetaword\n");
        fs::rename(&root, dir.path().join("old")).unwrap();
        fs::rename(&fresh, &root).unwrap();
        wait_until(Duration::from_secs(8), || {
            chunk_contains(&config.index_db(), "other/b.md", "betaword")
        });
    });
    assert_eq!(calls(&SILENT_WATCHES, &root), 2);
}

#[cfg(unix)]
#[test]
fn a_lane_that_passes_never_clears_the_failure_another_lane_retries() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    let root = dir.path().join("unmounted");
    let locked = root.join("locked.md");
    write(&locked, "# Locked\n\nlockedword\n");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&locked).is_ok() {
        // Running as root, so the mode does not block the read
        return;
    }

    let writer = Writer::open(&config).unwrap();
    let lane = |name: &str| ingest::Lane {
        sources: vec![name.into()],
        inbox: false,
        present: Vec::new(),
    };
    let failing = || {
        let (jobs, degraded) = writer.jobs().snapshot(clock::now_secs());
        (jobs["ingest"].failing.clone(), degraded)
    };
    ingest::ingest_lane(&config, &writer, &lane("other"), None).unwrap_err();
    write(&vault.join("note.md"), "# Note\n\nvaultword\n");
    ingest::ingest_lane(&config, &writer, &lane("vault"), None).unwrap();
    let (parts, degraded) = failing();
    assert_eq!(
        parts,
        vec![format!("other: PermissionDenied: {}", locked.display())]
    );
    assert!(degraded);

    fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).unwrap();
    ingest::ingest_lane(&config, &writer, &lane("other"), Some(&[locked])).unwrap();
    assert_eq!(failing(), (Vec::new(), false));
}

static REFUSED_WATCHES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// A poll watcher whose `watch` of a refused root fails, like an inotify add past its limit
struct Refusing(PollWatcher);

impl Watcher for Refusing {
    fn new<F: notify::EventHandler>(handler: F, config: NotifyConfig) -> notify::Result<Self> {
        PollWatcher::new(handler, config).map(Self)
    }

    fn watch(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
        if REFUSED_WATCHES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|refused| refused == path)
        {
            return Err(notify::Error::generic("refused"));
        }

        self.0.watch(path, mode)
    }

    fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        self.0.unwatch(path)
    }

    fn kind() -> notify::WatcherKind {
        PollWatcher::kind()
    }
}

#[test]
fn a_source_whose_first_watch_fails_stays_in_health_and_is_watched_on_a_retry() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    let root = dir.path().join("unmounted");
    write(&root.join("a.md"), "# A\n\nalphaword\n");
    REFUSED_WATCHES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(root.clone());
    let writer = Writer::open(&config).unwrap();
    let watch_failing = || {
        let (jobs, _) = writer.jobs().snapshot(clock::now_secs());
        jobs.get("watch")
            .map(|job| job.failing.clone())
            .unwrap_or_default()
    };
    run_watcher_as::<Refusing>(&config, &writer, || {
        wait_until(Duration::from_secs(8), || {
            watch_failing()
                .iter()
                .any(|part| part.starts_with("other: "))
        });
        // The vault lane reports its own watch on every tick and leaves the other lane's alone
        write(&vault.join("note.md"), "# Note\n\nvaultword\n");
        wait_until(Duration::from_secs(8), || {
            chunk_contains(&config.index_db(), "vault/note.md", "vaultword")
        });
        assert_eq!(watch_failing().len(), 1, "{:?}", watch_failing());

        REFUSED_WATCHES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|path| path != &root);
        wait_until(Duration::from_secs(8), || {
            chunk_contains(&config.index_db(), "other/a.md", "alphaword")
                && watch_failing().is_empty()
        });
        write(&root.join("b.md"), "# B\n\nbetaword\n");
        wait_until(Duration::from_secs(8), || {
            chunk_contains(&config.index_db(), "other/b.md", "betaword")
        });
    });
}

#[test]
fn reindex_refuses_while_a_source_with_docs_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    write(&vault.join("first.md"), "# First\n\nfirstword\n");
    let other = dir.path().join("unmounted");
    write(&other.join("kept.md"), "# Kept\n\nkeptword\n");
    run(&config).unwrap();

    fs::rename(&other, dir.path().join("away")).unwrap();
    let err = ingest::reindex(&config, ingest::Missing::Refuse).unwrap_err();
    assert!(err.to_string().contains("--force"), "{err:#}");
    assert!(chunk_contains(
        &config.index_db(),
        "other/kept.md",
        "keptword"
    ));

    ingest::reindex(&config, ingest::Missing::Drop).unwrap();
    assert!(!chunk_contains(
        &config.index_db(),
        "other/kept.md",
        "keptword"
    ));
    assert!(chunk_contains(
        &config.index_db(),
        "vault/first.md",
        "firstword"
    ));
}

#[test]
fn forget_source_drops_the_docs_of_an_emptied_source_only() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    write(&vault.join("first.md"), "# First\n\nfirstword\n");
    let other = dir.path().join("unmounted");
    write(&other.join("kept.md"), "# Kept\n\nkeptword\n");
    run(&config).unwrap();

    let writer = Writer::open(&config).unwrap();
    assert!(ingest::forget_source(&config, &writer, "other").is_err());
    fs::remove_file(other.join("kept.md")).unwrap();
    assert_eq!(ingest::forget_source(&config, &writer, "other").unwrap(), 1);
    assert!(!chunk_contains(
        &config.index_db(),
        "other/kept.md",
        "keptword"
    ));
    assert!(chunk_contains(
        &config.index_db(),
        "vault/first.md",
        "firstword"
    ));
}

#[test]
fn forget_source_refuses_a_slow_root_and_deletes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _) = two_source_config(dir.path());
    let other = dir.path().join("unmounted");
    write(&other.join("kept.md"), "# Kept\n\nkeptword\n");
    run(&config).unwrap();

    let writer = Writer::open(&config).unwrap();
    let _slow = stall::slow(&other, vec![Duration::from_millis(1500)]);
    let err = ingest::forget_source(&config, &writer, "other").unwrap_err();
    assert!(err.to_string().contains("did not answer"), "{err:#}");
    assert!(chunk_contains(
        &config.index_db(),
        "other/kept.md",
        "keptword"
    ));
}

#[cfg(unix)]
#[test]
fn an_unreadable_file_after_a_missing_source_is_retried_and_health_names_both() {
    let dir = tempfile::tempdir().unwrap();
    let (config, vault) = two_source_config(dir.path());
    let locked = vault.join("locked.md");
    write(&locked, "# Locked\n\nlockedword\n");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&locked).is_ok() {
        // Running as root, so the mode does not block the read
        return;
    }

    let writer = Writer::open(&config).unwrap();
    let err = ingest::ingest(&config, &writer).unwrap_err();
    match retry_set(&err, Changed::All) {
        Changed::Paths(paths) => {
            assert_eq!(paths.into_iter().collect::<Vec<_>>(), vec![locked.clone()]);
        }
        Changed::All => panic!("a full walk would repeat"),
    }
    let (jobs, _) = writer.jobs().snapshot(clock::now_secs());
    let job = &jobs["ingest"];
    let message = &job.last_error.as_ref().unwrap().message;
    assert_eq!(message, &format!("PermissionDenied: {}", locked.display()));
    assert!(job.missing[0].starts_with("other: "), "{jobs:?}");
}

#[test]
fn watcher_drains_inbox_markdown() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let data = dir.path().join("data");
    fs::create_dir_all(vault.join("inbox")).unwrap();
    fs::create_dir_all(&data).unwrap();
    write(&vault.join("note.md"), "# Note\n\nhello\n");
    let config = config::parse(&format!(
        r#"
vault = "{0}"
data_dir = "{1}"
[[sources]]
name = "vault"
path = "{0}"
glob = "**/*.md"
scope = "global"
read_only = false
"#,
        vault.display(),
        data.display()
    ))
    .unwrap();

    run(&config).unwrap();
    assert_eq!(count_docs(&config.index_db()), 1);

    let writer = Writer::open(&config).unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    thread::scope(|scope| {
        let (stop_tx, stop_rx) = mpsc::channel();
        let _stop = StopOnDrop(stop_tx);
        scope.spawn(|| {
            let stop_rx = stop_rx;
            watch_with::<PollWatcher>(
                &config,
                &writer,
                &stop_rx,
                NotifyConfig::default()
                    .with_poll_interval(Duration::from_millis(100))
                    .with_compare_contents(true),
                Duration::from_millis(80),
                Some(ready_tx),
                None,
            )
            .unwrap();
        });
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("watcher started");

        write(
            &vault.join("inbox/drop-note.md"),
            "# Dropped\n\nwatchinboxword in the body.\n",
        );
        wait_until(Duration::from_secs(8), || {
            chunk_contains(
                &config.personal_db(),
                "vault/docs/unsorted/drop-note.md",
                "watchinboxword",
            )
        });
        assert!(!vault.join("inbox/drop-note.md").exists());
        assert!(vault.join("docs/unsorted/drop-note.md").is_file());
        assert!(vault.join("attachments/drop-note.md").is_file());

        // What a client sends lands in a hidden folder, which the watch must see too
        write(
            &vault.join("inbox/.uploads/sent.md"),
            "# Sent\n\nsentword\n",
        );
        wait_until(Duration::from_secs(8), || {
            vault.join("docs/unsorted/sent.md").is_file()
        });
    });
}
