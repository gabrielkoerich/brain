//! `brain save` lands each Claude memory file that changed. A stat decides whether to read a file
//! and its hash whether to send it. `memory.json` in the state folder records what landed

use std::collections::BTreeMap;
use std::fs::{self, File, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::store::db::Written;
use crate::text::fsio::atomic_write;
use crate::vault::import::{default_claude_projects, sha256_hex};
use crate::vault::repo::{repo_of_project, should_skip};
use crate::vault::write::MemoryFile;

pub const STATE_FILE: &str = "memory.json";

/// What happened to one memory file the client sent
pub enum Delivered {
    /// The server answered with the note
    Landed(Written),
    /// The write waits in the spool
    Queued,
    /// The server refused it, so it is not sent again until the file changes
    Refused(String),
}

/// What one sync did
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub landed: usize,
    pub queued: usize,
    pub refused: usize,
    /// Read because the stat changed, and not sent because the content did not
    pub unchanged: usize,
    /// Changed files the budget left for the next sync
    pub left: usize,
}

impl Stats {
    pub fn any(&self) -> bool {
        *self != Self::default()
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    /// By `<encoded project folder>/<file name>`
    files: BTreeMap<String, Seen>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Seen {
    mtime_ns: u64,
    size: u64,
    /// None for a file whose folder maps to no repo, which is never read
    hash: Option<String>,
    /// The note's rev when the file last landed. None when it waits in the spool or was parked
    rev: Option<i64>,
}

struct Changed {
    key: String,
    dir: String,
    name: String,
    path: PathBuf,
    mtime_ns: u64,
    size: u64,
}

/**
 * Sends each memory file under `home` whose stat and content changed since it last landed. The
 * folder named `first`, the current session's, goes first. Sending stops at `budget`, and the
 * files left go out on the next sync. A file deleted on disk is never sent, so its note stays
 **/
pub fn sync(
    home: &Path,
    state_dir: &Path,
    first: Option<&str>,
    budget: Duration,
    deliver: &mut dyn FnMut(&MemoryFile) -> Result<Delivered>,
) -> Result<Stats> {
    let started = Instant::now();
    let Some(_lock) = lock(state_dir)? else {
        return Ok(Stats::default());
    };
    let state_path = state_dir.join(STATE_FILE);
    let mut state = load(&state_path);
    let mut stats = Stats::default();
    let projects = default_claude_projects(home);
    for file in changed_files(&projects, first, &state) {
        if started.elapsed() >= budget {
            stats.left += 1;
            continue;
        }

        let mut seen = Seen {
            mtime_ns: file.mtime_ns,
            size: file.size,
            hash: None,
            rev: None,
        };
        let Some(repo) = repo_of_project(&projects.join(&file.dir), home) else {
            state.files.insert(file.key, seen);
            store(&state_path, &state)?;
            continue;
        };

        let bytes = match fs::read(&file.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err).with_context(|| format!("read {}", file.path.display())),
        };
        let prev = state.files.get(&file.key).cloned();
        let hash = sha256_hex(&bytes);
        seen.hash = Some(hash.clone());
        if let Some(prev) = &prev
            && prev.hash.as_deref() == Some(hash.as_str())
        {
            seen.rev = prev.rev;
            stats.unchanged += 1;
            state.files.insert(file.key, seen);
            store(&state_path, &state)?;
            continue;
        }

        let Ok(text) = String::from_utf8(bytes) else {
            eprintln!("memory {}: not utf-8", file.key);
            stats.refused += 1;
            state.files.insert(file.key, seen);
            store(&state_path, &state)?;
            continue;
        };
        let req = MemoryFile {
            project: repo,
            dir: file.dir,
            name: file.name,
            text,
            rev: prev.and_then(|prev| prev.rev),
            idempotency_key: idempotency_key(&file.key, &hash),
        };
        match deliver(&req)? {
            Delivered::Landed(written) => {
                stats.landed += 1;
                seen.rev = (written.status != "conflict").then_some(written.rev);
            }
            Delivered::Queued => stats.queued += 1,
            Delivered::Refused(why) => {
                eprintln!("memory {}: refused: {why}", file.key);
                stats.refused += 1;
            }
        }
        state.files.insert(file.key, seen);
        store(&state_path, &state)?;
    }
    Ok(stats)
}

/**
 * One sync at a time per state folder, held until the sync ends. Each sync reads the state once
 * and writes all of it back, so two at once would send every changed file twice and the last
 * write would drop what the other recorded. None when another sync holds it: that sync sends
 * the same files, so this one has nothing to do
 **/
fn lock(state_dir: &Path) -> Result<Option<File>> {
    fs::create_dir_all(state_dir).with_context(|| format!("create {}", state_dir.display()))?;
    let path = state_dir.join("memory.lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => {
            Err(err).with_context(|| format!("lock {}", path.display()))
        }
    }
}

/// The memory files whose stat differs from the one recorded, one stat call each
fn changed_files(projects: &Path, first: Option<&str>, state: &State) -> Vec<Changed> {
    let Ok(entries) = fs::read_dir(projects) else {
        return Vec::new();
    };
    let mut dirs: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.') && !should_skip(name))
        .collect();
    dirs.sort();
    if let Some(at) = first.and_then(|first| dirs.iter().position(|dir| dir == first)) {
        let dir = dirs.remove(at);
        dirs.insert(0, dir);
    }

    let mut out = Vec::new();
    for dir in dirs {
        let memory = projects.join(&dir).join("memory");
        let Ok(files) = fs::read_dir(&memory) else {
            continue;
        };
        let mut names: Vec<String> = files
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| {
                Path::new(name).extension().and_then(|ext| ext.to_str()) == Some("md")
                    && !name.starts_with('.')
            })
            .collect();
        names.sort();
        for name in names {
            let path = memory.join(&name);
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .and_then(|since| u64::try_from(since.as_nanos()).ok())
                .unwrap_or(0);
            let size = meta.len();
            let key = format!("{dir}/{name}");
            let same = state
                .files
                .get(&key)
                .is_some_and(|seen| seen.mtime_ns == mtime_ns && seen.size == size);
            if same {
                continue;
            }

            out.push(Changed {
                key,
                dir: dir.clone(),
                name,
                path,
                mtime_ns,
                size,
            });
        }
    }
    out
}

/// A lost or broken state file starts over, and the server answers `unchanged` for what it holds
fn load(path: &Path) -> State {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|err| {
            eprintln!(
                "memory: {} is unreadable, starting over: {err}",
                path.display()
            );
            State::default()
        }),
        Err(_) => State::default(),
    }
}

fn store(path: &Path, state: &State) -> Result<()> {
    atomic_write(path, &serde_json::to_vec(state)?)
}

/// New for each send, so a file that goes back to an older text is not taken for that old write
fn idempotency_key(key: &str, hash: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let digest = sha256_hex(format!("{key}\n{hash}\n{nanos}").as_bytes());
    format!("memory-{}", &digest[..32])
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;

    use super::*;
    use crate::testing::{BLOCKED, NO_WAIT};

    const DIR: &str = "-Users-alice-Projects-alpha";

    fn repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        let git = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(git.success(), "git init {}", dir.display());
    }

    struct Tree {
        _dir: tempfile::TempDir,
        home: PathBuf,
        state: PathBuf,
    }

    impl Tree {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            let state = dir.path().join("state");
            fs::create_dir_all(&state).unwrap();
            repo(&home.join("Projects/alpha"));
            Self {
                _dir: dir,
                home,
                state,
            }
        }

        fn file(&self, dir: &str, name: &str) -> PathBuf {
            self.home
                .join(".claude/projects")
                .join(dir)
                .join("memory")
                .join(name)
        }

        fn write(&self, dir: &str, name: &str, text: &str) {
            let file = self.file(dir, name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
            // The folder's transcript records where Claude ran, under the test home
            let rel = dir
                .trim_start_matches("-Users-alice")
                .trim_start_matches('-');
            let cwd = self.home.join(rel.replace('-', "/"));
            fs::write(
                self.home.join(".claude/projects").join(dir).join("t.jsonl"),
                format!("{{\"cwd\":\"{}\"}}\n", cwd.display()),
            )
            .unwrap();
        }

        fn sync(&self, sent: &RefCell<Vec<MemoryFile>>) -> Stats {
            sync(
                &self.home,
                &self.state,
                None,
                Duration::from_secs(30),
                &mut |req| {
                    sent.borrow_mut().push(req.clone());
                    Ok(Delivered::Landed(Written {
                        id: "index:1".into(),
                        path: "vault/x.md".into(),
                        rev: i64::try_from(sent.borrow().len()).unwrap(),
                        status: "active".into(),
                        scope: "project".into(),
                        project: Some("alpha".into()),
                        superseded: Vec::new(),
                    }))
                },
            )
            .unwrap()
        }
    }

    #[test]
    fn a_touched_file_is_read_and_never_sent() {
        let home = Tree::new();
        home.write(DIR, "rule.md", "Deploys go through the deploy script\n");
        let sent = RefCell::new(Vec::new());
        assert_eq!(home.sync(&sent).landed, 1);
        assert_eq!(sent.borrow()[0].project, "alpha");
        assert_eq!(sent.borrow()[0].rev, None);

        // A copy back from a backup has a new mtime and the same bytes
        let later = SystemTime::now() + Duration::from_secs(60);
        fs::File::options()
            .write(true)
            .open(home.file(DIR, "rule.md"))
            .unwrap()
            .set_modified(later)
            .unwrap();
        let stats = home.sync(&sent);
        assert_eq!(stats.unchanged, 1, "{stats:?}");
        assert_eq!(sent.borrow().len(), 1, "a touch sent the file");

        // Nothing changed at all, so the state file is not written again
        let state = home.state.join(STATE_FILE);
        let before = fs::metadata(&state).unwrap().modified().unwrap();
        assert!(!home.sync(&sent).any(), "an unchanged file did something");
        assert_eq!(fs::metadata(&state).unwrap().modified().unwrap(), before);

        // An edit sends the rev the last landing returned
        home.write(DIR, "rule.md", "Deploys go through setup.sh\n");
        assert_eq!(home.sync(&sent).landed, 1);
        assert_eq!(sent.borrow()[1].rev, Some(1));
    }

    #[test]
    fn two_syncs_at_once_send_each_file_once_and_keep_what_both_recorded() {
        let home = Tree::new();
        home.write(DIR, "a.md", "alpha one\n");
        home.write(DIR, "b.md", "alpha two\n");
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let landed = |rev| Written {
            id: "index:1".into(),
            path: "vault/x.md".into(),
            rev,
            status: "active".into(),
            scope: "project".into(),
            project: Some("alpha".into()),
            superseded: Vec::new(),
        };

        let tree = &home;
        thread::scope(|scope| {
            let slow = scope.spawn(move || {
                let mut sent = 0;
                let stats = sync(&tree.home, &tree.state, None, BLOCKED, &mut |_| {
                    sent += 1;
                    let _ = started_tx.send(());
                    // A dropped sender ends the wait, so a failed test never leaves this thread
                    let _ = release_rx.recv_timeout(BLOCKED);
                    Ok(Delivered::Landed(landed(1)))
                })
                .unwrap();
                (stats, sent)
            });
            started_rx.recv_timeout(NO_WAIT).unwrap();

            // The first sync is in the middle of a send, as a second Stop hook finds it
            let began = Instant::now();
            let sent = RefCell::new(Vec::new());
            let stats = home.sync(&sent);
            assert!(began.elapsed() < NO_WAIT, "{:?}", began.elapsed());
            assert!(!stats.any(), "{stats:?}");
            assert_eq!(sent.borrow().len(), 0, "a file went out twice");

            drop(release_tx);
            let (stats, count) = slow.join().unwrap();
            assert_eq!((stats.landed, count), (2, 2), "{stats:?}");
        });

        // Both files are recorded, so the next sync sends nothing
        let sent = RefCell::new(Vec::new());
        assert!(!home.sync(&sent).any());
        assert_eq!(sent.borrow().len(), 0);
        let mut files: Vec<String> = fs::read_dir(&home.state)
            .unwrap()
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        files.sort();
        assert_eq!(files, ["memory.json", "memory.lock"], "a temp file stayed");
    }

    #[test]
    fn an_unmapped_folder_is_never_sent_and_the_session_folder_goes_first() {
        let home = Tree::new();
        repo(&home.home.join("Projects/beta"));
        home.write(DIR, "a.md", "alpha\n");
        home.write("-Users-alice-Projects-beta", "b.md", "beta\n");
        home.write("-private-tmp-scratch", "c.md", "nowhere\n");
        let sent = RefCell::new(Vec::new());
        let stats = sync(
            &home.home,
            &home.state,
            Some("-Users-alice-Projects-beta"),
            Duration::from_secs(30),
            &mut |req| {
                sent.borrow_mut().push(req.clone());
                Ok(Delivered::Queued)
            },
        )
        .unwrap();
        assert_eq!(stats.queued, 2, "{stats:?}");
        let names: Vec<String> = sent.borrow().iter().map(|req| req.name.clone()).collect();
        assert_eq!(names, ["b.md", "a.md"]);
    }
}
