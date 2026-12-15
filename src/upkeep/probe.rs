use std::collections::HashMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError};
use std::thread::Builder;
use std::time::{Duration, Instant};

use crate::config::Source;

/// How long a caller waits for a source root to answer before it counts as missing
pub const WAIT: Duration = Duration::from_secs(1);

/// A probe pending this long is stuck on a dead mount, and a new mount may answer a fresh one
const STALE: Duration = Duration::from_secs(60);

/// Probe threads one source may hold, so a root that hangs again costs at most this many
const MAX_PROBES: usize = 2;

/// A full slot pending this long is dropped from the list, so a third mount at the path is seen
const EXPIRE: Duration = Duration::from_mins(10);

/// Dropped probe threads one source may leave running, until each one answers
const MAX_LEAKED: usize = 8;

/// A root's device and inode. They change when a mount comes, goes or is swapped
pub type RootId = (u64, u64);

/// What a probe found. `Empty` may be an unmounted mount point, and `TimedOut` a slow root
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Present(RootId),
    /// The root is a folder that holds nothing the source indexes
    Empty,
    Absent,
    TimedOut,
}

enum State {
    Pending,
    Done(Answer),
}

struct Probe {
    started: Instant,
    result: Mutex<State>,
    done: Condvar,
    /// Set under the `PROBES` lock when the probe leaves its slot, so its thread counts itself out
    leaked: AtomicBool,
}

#[derive(Default)]
struct Slots {
    probes: Vec<Arc<Probe>>,
    leaked: usize,
}

static PROBES: LazyLock<Mutex<HashMap<PathBuf, Slots>>> = LazyLock::new(Mutex::default);

/// The root's id when it answers within `WAIT`, as `check` finds it
pub fn probe(source: &Source) -> Option<RootId> {
    match check(source) {
        Answer::Present(id) => Some(id),
        Answer::Empty | Answer::Absent | Answer::TimedOut => None,
    }
}

/**
 * Whether a source root is mounted, and its id when it is. A read on a hung NFS, SMB or sshfs mount
 * sleeps in the kernel and cannot be stopped, so the read runs on a helper thread and a root that
 * does not answer within `WAIT` times out. A caller that finds a probe in flight waits only for what
 * is left of its `WAIT`. A probe pending past `STALE` is left behind and a fresh one starts, since
 * a lazy unmount and a new mount at the same path never wake the old one. When both slots are stuck,
 * the oldest leaves its slot after `EXPIRE`, and its thread runs on until the kernel wakes it
 **/
pub fn check(source: &Source) -> Answer {
    let probe = {
        let mut probes = PROBES.lock().unwrap_or_else(PoisonError::into_inner);
        let slots = probes.entry(source.path.clone()).or_default();
        slots.probes.retain(|probe| probe.pending());
        if slots.probes.len() >= MAX_PROBES
            && slots.leaked < MAX_LEAKED
            && slots.probes[0].started.elapsed() >= EXPIRE
        {
            let old = slots.probes.remove(0);
            old.leaked.store(true, Ordering::SeqCst);
            slots.leaked += 1;
            eprintln!(
                "probe {}: a check stuck for {:?} leaves its slot, {} such threads still run",
                source.path.display(),
                old.started.elapsed(),
                slots.leaked
            );
        }
        let list = &mut slots.probes;
        let fresh = list
            .iter()
            .rev()
            .find(|probe| probe.started.elapsed() < STALE)
            .or_else(|| list.last().filter(|_| list.len() >= MAX_PROBES));
        if let Some(probe) = fresh {
            Arc::clone(probe)
        } else {
            let probe = Arc::new(Probe {
                started: Instant::now(),
                result: Mutex::new(State::Pending),
                done: Condvar::new(),
                leaked: AtomicBool::new(false),
            });
            let slot = Arc::clone(&probe);
            let root = source.clone();
            let spawned = Builder::new().name("source-probe".into()).spawn(move || {
                let answer = root_answer(&root);
                *slot.result.lock().unwrap_or_else(PoisonError::into_inner) = State::Done(answer);
                slot.done.notify_all();
                let mut probes = PROBES.lock().unwrap_or_else(PoisonError::into_inner);
                if slot.leaked.load(Ordering::SeqCst)
                    && let Some(slots) = probes.get_mut(&root.path)
                {
                    slots.leaked = slots.leaked.saturating_sub(1);
                }
            });
            if spawned.is_err() {
                return Answer::TimedOut;
            }

            list.push(Arc::clone(&probe));
            probe
        }
    };
    let left = WAIT.saturating_sub(probe.started.elapsed());
    let guard = probe.result.lock().unwrap_or_else(PoisonError::into_inner);
    let (guard, _) = probe
        .done
        .wait_timeout_while(guard, left, |result| matches!(result, State::Pending))
        .unwrap_or_else(PoisonError::into_inner);
    match *guard {
        State::Pending => Answer::TimedOut,
        State::Done(answer) => answer,
    }
}

impl Probe {
    fn pending(&self) -> bool {
        matches!(
            *self.result.lock().unwrap_or_else(PoisonError::into_inner),
            State::Pending
        )
    }
}

/**
 * A root counts as mounted when it holds a folder or a file the source glob matches. Hidden entries
 * do not count, so a mount point that holds only `.DS_Store` or `.directory` answers `Empty` and a
 * pass keeps its docs. An empty folder may be a mount point too
 **/
fn root_answer(source: &Source) -> Answer {
    #[cfg(test)]
    stall::wait(&source.path);
    let Ok(meta) = fs::metadata(&source.path) else {
        return Answer::Absent;
    };
    let id = file_id(&meta);
    if !meta.is_dir() {
        return Answer::Present(id);
    }

    // An unreadable root is present, so the pass that reads it fails loudly
    let Ok(entries) = fs::read_dir(&source.path) else {
        return Answer::Present(id);
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }

        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() || (kind.is_file() && source.matches_rel(&source.rel(entry.path()))) {
            return Answer::Present(id);
        }
    }
    Answer::Empty
}

#[cfg(unix)]
fn file_id(meta: &fs::Metadata) -> RootId {
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn file_id(_meta: &fs::Metadata) -> RootId {
    (0, 0)
}

/// Makes a root hang like a dead network mount, or answer slowly, until the guard drops
#[cfg(test)]
pub mod stall {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Condvar, Mutex, PoisonError};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{PROBES, Probe, State};

    /// Each root with no delays hangs, one with delays answers after the next one in turn
    static STALLED: Mutex<Vec<(PathBuf, Vec<Duration>, usize)>> = Mutex::new(Vec::new());

    pub struct Stall(PathBuf);

    pub fn root(path: &Path) -> Stall {
        slow(path, Vec::new())
    }

    /// Each probe of `path` takes the next of `delays`, and the list starts again at its end
    pub fn slow(path: &Path, delays: Vec<Duration>) -> Stall {
        STALLED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((path.to_path_buf(), delays, 0));
        Stall(path.to_path_buf())
    }

    /// Leaves a probe of `path` that started `age` ago and never answers, like one a lazy unmount left
    pub fn stuck(path: &Path, age: Duration) {
        let probe = Arc::new(Probe {
            started: Instant::now().checked_sub(age).unwrap_or_else(Instant::now),
            result: Mutex::new(State::Pending),
            done: Condvar::new(),
            leaked: AtomicBool::new(false),
        });
        PROBES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(path.to_path_buf())
            .or_default()
            .probes
            .push(probe);
    }

    impl Drop for Stall {
        fn drop(&mut self) {
            STALLED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|(path, _, _)| path != &self.0);
        }
    }

    pub(super) fn wait(path: &Path) {
        let delay = {
            let mut stalled = STALLED.lock().unwrap_or_else(PoisonError::into_inner);
            let Some((_, delays, next)) =
                stalled.iter_mut().find(|(stalled, _, _)| stalled == path)
            else {
                return;
            };
            if delays.is_empty() {
                None
            } else {
                let delay = delays[*next % delays.len()];
                *next += 1;
                Some(delay)
            }
        };
        if let Some(delay) = delay {
            thread::sleep(delay);
            return;
        }

        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(60)
            && STALLED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|(stalled, _, _)| stalled == path)
        {
            thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::stall::{slow, stuck};
    use super::*;
    use crate::config::Scope;

    fn source(path: &Path) -> Source {
        Source {
            name: "other".into(),
            path: path.to_path_buf(),
            glob: "**/*.md".into(),
            scope: Scope::Global,
            project: None,
            scope_rules: Vec::new(),
            url_template: None,
            read_only: true,
            ui_writable: false,
            forced_scopes: Vec::new(),
        }
    }

    #[test]
    fn a_probe_stuck_past_stale_gives_way_to_a_fresh_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("mount");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("note.md"), "# Note\n").unwrap();
        let source = source(&root);

        // A lazy unmount left a probe hung on the old mount, and a new mount sits at the path
        stuck(&root, Duration::from_secs(30));
        assert_eq!(check(&source), Answer::TimedOut);
        let stale = STALE + Duration::from_secs(1);
        PROBES.lock().unwrap().remove(&root);
        stuck(&root, stale);
        assert!(matches!(check(&source), Answer::Present(_)));

        // Two stuck probes are the bound, so a third never starts
        PROBES.lock().unwrap().remove(&root);
        stuck(&root, stale);
        stuck(&root, stale);
        assert_eq!(check(&source), Answer::TimedOut);
        assert_eq!(PROBES.lock().unwrap()[&root].probes.len(), MAX_PROBES);
    }

    #[test]
    fn a_third_mount_after_two_lazy_unmounts_is_seen_once_a_slot_expires() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("mount");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("note.md"), "# Note\n").unwrap();
        let source = source(&root);

        stuck(&root, EXPIRE + Duration::from_secs(1));
        stuck(&root, STALE + Duration::from_secs(1));
        assert!(matches!(check(&source), Answer::Present(_)));
        let probes = PROBES.lock().unwrap();
        assert_eq!(probes[&root].leaked, 1);
        assert!(probes[&root].probes.len() <= MAX_PROBES);
    }

    #[test]
    fn leaked_probes_stop_at_their_bound() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("mount");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("note.md"), "# Note\n").unwrap();
        let source = source(&root);

        stuck(&root, EXPIRE + Duration::from_secs(1));
        stuck(&root, EXPIRE + Duration::from_secs(1));
        PROBES.lock().unwrap().get_mut(&root).unwrap().leaked = MAX_LEAKED;
        assert_eq!(check(&source), Answer::TimedOut);
        assert_eq!(PROBES.lock().unwrap()[&root].probes.len(), MAX_PROBES);
    }

    #[test]
    fn an_empty_root_is_empty_a_gone_one_absent_and_a_slow_one_times_out() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(check(&source(&dir.path().join("gone"))), Answer::Absent);
        let source = source(dir.path());
        assert_eq!(check(&source), Answer::Empty);
        assert_eq!(probe(&source), None);
        fs::write(dir.path().join("note.md"), "# Note\n").unwrap();
        let _slow = slow(dir.path(), vec![WAIT * 3]);
        assert_eq!(check(&source), Answer::TimedOut);
    }
}
