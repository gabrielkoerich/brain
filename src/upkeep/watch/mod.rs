#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::thread::Builder;
use std::time::{Duration, Instant};
use std::{fs, mem};

use anyhow::{Context, Result};
use notify::event::{AccessKind, AccessMode};
use notify::{Config as NotifyConfig, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::config::{self, Config, Source};
use crate::store::db::Writer;
use crate::store::errors::Unreadable;
use crate::store::jobs::Outcome;
use crate::upkeep::ingest;
use crate::upkeep::probe::{self, Answer, RootId};

const MAX_RETRY: Duration = Duration::from_secs(30);

/// A watched root that times out for this long without a break loses its watch
const DROP_AFTER: Duration = Duration::from_secs(30);

/// How often the local lane probes its roots. A root on local disk cannot hang like a mount
const LOCAL_PROBE_EVERY: Duration = Duration::from_secs(10);

/// The longest gap between two drops of the watches by a watcher error that repeats
const MAX_DROP_GAP: Duration = Duration::from_mins(30);

pub fn watch(
    config: &Config,
    writer: &Writer,
    stop: &mpsc::Receiver<()>,
    indexing: Option<&Arc<AtomicBool>>,
) -> Result<()> {
    let result = watch_with::<RecommendedWatcher>(
        config,
        writer,
        stop,
        NotifyConfig::default(),
        Duration::from_millis(400),
        None,
        indexing,
    );
    if let Err(err) = &result {
        writer.record("watch", Some("watcher"), Outcome::Failed(err));
    }
    result
}

/**
 * Watches the vault and the data dir on this thread, and each other source on a thread of its own
 * with its own watcher. A watch, a walk or a read on a hung mount sleeps in the kernel with no
 * bound, so it holds only its own source's lane. A lane thread stops when this call returns
 **/
fn watch_with<W: Watcher + 'static>(
    config: &Config,
    writer: &Writer,
    stop: &mpsc::Receiver<()>,
    notify_config: NotifyConfig,
    debounce: Duration,
    ready: Option<mpsc::Sender<()>>,
    indexing: Option<&Arc<AtomicBool>>,
) -> Result<()> {
    fs::create_dir_all(config.raw_dir())
        .with_context(|| format!("create {}", config.raw_dir().display()))?;
    let (local, external): (Vec<Source>, Vec<Source>) = config
        .indexed_sources()
        .into_iter()
        .partition(|source| local(config, source));
    let mut stops = Vec::new();
    for source in external {
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        stops.push(stop_tx);
        let config = config.clone();
        let writer = writer.clone();
        let indexing = indexing.cloned();
        let first = first(indexing.as_deref());
        Builder::new()
            .name(format!("watch-{}", source.name))
            .spawn(move || {
                let name = source.name.clone();
                let scope = ingest::Lane {
                    sources: vec![name.clone()],
                    inbox: false,
                    present: Vec::new(),
                };
                let result = Lane::<W>::start(scope, vec![source], notify_config, first).and_then(
                    |mut lane| {
                        lane.run(&config, &writer, &stop_rx, debounce, &|| {
                            held(indexing.as_deref())
                        })
                    },
                );
                if let Err(err) = result {
                    eprintln!("watch {name}: {err:#}");
                    writer.record("watch", Some(&name), Outcome::Failed(&err));
                }
            })
            .context("start a source watcher")?;
    }
    let scope = ingest::Lane {
        sources: local.iter().map(|source| source.name.clone()).collect(),
        inbox: true,
        present: Vec::new(),
    };
    let mut lane = Lane::<W>::start(
        scope,
        local,
        notify_config,
        first(indexing.map(Arc::as_ref)),
    )?;
    if let Some(ready) = ready {
        let _ = ready.send(());
    }
    let result = lane.run(config, writer, stop, debounce, &|| {
        held(indexing.map(Arc::as_ref))
    });
    drop(stops);
    result
}

fn held(indexing: Option<&AtomicBool>) -> bool {
    indexing.is_some_and(|flag| flag.load(Ordering::SeqCst))
}

/// While the first ingest runs, a lane holds file events and runs one full pass when it ends. That
/// pass also covers events before the watch started
fn first(indexing: Option<&AtomicBool>) -> Changed {
    if indexing.is_some() {
        Changed::All
    } else {
        Changed::default()
    }
}

/// Sources on local disk, which share the main lane. The rest may be network mounts
fn local(config: &Config, source: &Source) -> bool {
    source.name == config::SESSIONS
        || source.path.starts_with(&config.vault)
        || source.path.starts_with(&config.data_dir)
}

struct Watched {
    source: Source,
    id: RootId,
    /// When the probes of this root started to time out, `None` while it answers
    timed_out: Option<Instant>,
}

/// Some sources, their watcher, and the passes and retries over them. One pass runs at a time
struct Lane<W> {
    watcher: W,
    events: mpsc::Receiver<notify::Result<notify::Event>>,
    scope: ingest::Lane,
    // A source with no files, or no path, is unmounted as far as a pass can tell, and its watch
    // would not see a mount arrive. It is watched once it holds an entry
    watched: Vec<Watched>,
    unwatched: Vec<Source>,
    changed: Changed,
    // A failed pass moves its paths to `retry`, which runs on a doubling backoff up to a cap. New
    // events keep the normal debounce, so one broken file or source does not hold back the rest
    retry: Changed,
    failures: u32,
    retry_at: Instant,
    /// Why the last watch of a present root failed. The root stays in `unwatched`, and each tick
    /// tries it again
    watch_error: Option<anyhow::Error>,
    /// When a watcher error last dropped the watches, and the gap that must pass before another
    /// error drops them. The gap doubles on each repeat, up to `MAX_DROP_GAP`
    lost_at: Option<Instant>,
    lost_gap: Duration,
    /// When the local lane last probed its watched roots
    probed: Option<Instant>,
    /// How long a root may time out before it loses its watch, `DROP_AFTER` outside the tests
    drop_after: Duration,
}

impl<W: Watcher> Lane<W> {
    fn start(
        scope: ingest::Lane,
        sources: Vec<Source>,
        notify_config: NotifyConfig,
        changed: Changed,
    ) -> Result<Self> {
        let (tx, events) = mpsc::channel();
        let watcher = W::new(tx, notify_config).context("start file watcher")?;
        let mut lane = Self {
            watcher,
            events,
            scope,
            watched: Vec::new(),
            unwatched: Vec::new(),
            changed,
            retry: Changed::default(),
            failures: 0,
            retry_at: Instant::now(),
            watch_error: None,
            lost_at: None,
            lost_gap: DROP_AFTER,
            probed: None,
            drop_after: DROP_AFTER,
        };
        for source in sources {
            match probe::probe(&source) {
                Some(id) => {
                    lane.watch_root(source, id);
                }
                None => lane.unwatched.push(source),
            }
        }
        Ok(lane)
    }

    /// Watches a root that answered, or leaves it in `unwatched` with the error
    fn watch_root(&mut self, source: Source, id: RootId) -> bool {
        match self
            .watcher
            .watch(&source.path, RecursiveMode::Recursive)
            .with_context(|| format!("watch {}", source.path.display()))
        {
            Ok(()) => {
                self.scope.present.push(source.name.clone());
                self.watched.push(Watched {
                    source,
                    id,
                    timed_out: None,
                });
                true
            }
            Err(err) => {
                eprintln!("watch: {err:#}");
                self.watch_error = Some(err);
                self.unwatched.push(source);
                false
            }
        }
    }

    /// Records this lane's watches in /health, apart from the other lanes
    fn report_watch(&self, writer: &Writer) {
        let part = self.scope.sources.join(",");
        match &self.watch_error {
            Some(err) => writer.record("watch", Some(&part), Outcome::Failed(err)),
            None => writer.record("watch", Some(&part), Outcome::Done),
        }
    }

    fn run(
        &mut self,
        config: &Config,
        writer: &Writer,
        stop: &mpsc::Receiver<()>,
        debounce: Duration,
        held: &dyn Fn() -> bool,
    ) -> Result<()> {
        self.report_watch(writer);
        let mut ticked = Instant::now();
        loop {
            match stop.try_recv() {
                Ok(()) | Err(TryRecvError::Disconnected) => return Ok(()),
                Err(TryRecvError::Empty) => {}
            }
            match self.events.recv_timeout(debounce) {
                Ok(Ok(event)) => self.changed.add(event),
                Ok(Err(err)) => self.lose_watches(writer, err),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
            // Events that arrive faster than `debounce` never time out the wait, so a tick is
            // also due by elapsed time
            if ticked.elapsed() >= debounce {
                ticked = Instant::now();
                self.check_roots();
                self.report_watch(writer);
                if !held() {
                    self.passes(config, writer, debounce);
                }
            }
        }
    }

    /**
     * A watcher error may mean a watch is gone, as on a network mount that dropped, so every root
     * of the lane is unwatched and the next tick probes it, watches it again and walks it. An error
     * that repeats is only logged until a gap has passed, and the gap doubles on each repeat. On a
     * repeat a root that answers with the same id is watched again in place, so no edit falls in a window with
     * no watch and no walk, and an error that never stops does not walk a source on each tick
     **/
    fn lose_watches(&mut self, writer: &Writer, err: notify::Error) {
        let paths = err.paths.clone();
        let err = anyhow::Error::new(err).context("file watcher");
        eprintln!("watch: {err:#}");
        let part = self.scope.sources.join(",");
        writer.record("watch", Some(&part), Outcome::Failed(&err));
        let repeat = match self.lost_at.map(|at| at.elapsed()) {
            Some(since) if since < self.lost_gap => return,
            Some(since) if since < self.lost_gap.saturating_mul(4) => {
                self.lost_gap = self.lost_gap.saturating_mul(2).min(MAX_DROP_GAP);
                true
            }
            _ => {
                self.lost_gap = DROP_AFTER;
                false
            }
        };

        self.lost_at = Some(Instant::now());
        self.scope.present.clear();
        for root in mem::take(&mut self.watched) {
            if repeat && probe::check(&root.source) == Answer::Present(root.id) {
                // A failed watch of a new directory leaves it unwatched. Watching the root again
                // adds the missing directories, and the walk covers what they saw before that
                if self
                    .watcher
                    .watch(&root.source.path, RecursiveMode::Recursive)
                    .is_ok()
                {
                    if paths.iter().any(|path| path.starts_with(&root.source.path)) {
                        self.changed.add_path(root.source.path.clone());
                    }
                    self.scope.present.push(root.source.name.clone());
                    self.watched.push(root);
                    continue;
                }
            }
            let _ = self.watcher.unwatch(&root.source.path);
            self.unwatched.push(root.source);
        }
    }

    /**
     * A source that came back is watched again and walked once. One that went away loses its watch,
     * since inotify drops it on an unmount, and one whose root changed was remounted or swapped, so
     * its old watch follows the old root. A root that times out keeps its watch until it has timed
     * out for `DROP_AFTER`, so a slow mount does not flap into a re-watch and a walk of every file
     **/
    fn check_roots(&mut self) {
        self.watch_error = None;
        let due = !self.scope.inbox
            || self
                .probed
                .is_none_or(|at| at.elapsed() >= LOCAL_PROBE_EVERY);
        if due {
            self.probed = Some(Instant::now());
            self.probe_watched();
        } else {
            // A list up to 10 s old would let a pass delete the docs of a root removed since
            self.scope.present.clear();
        }
        for source in mem::take(&mut self.unwatched) {
            match probe::probe(&source) {
                Some(id) => self.rewatch(source, id),
                None => self.unwatched.push(source),
            }
        }
    }

    fn probe_watched(&mut self) {
        self.scope.present.clear();
        for mut root in mem::take(&mut self.watched) {
            let answer = probe::check(&root.source);
            if answer == Answer::TimedOut
                && root.timed_out.get_or_insert_with(Instant::now).elapsed() < self.drop_after
            {
                self.watched.push(root);
                continue;
            }

            match answer {
                Answer::Present(now) if now == root.id => {
                    root.timed_out = None;
                    self.scope.present.push(root.source.name.clone());
                    self.watched.push(root);
                }
                Answer::Present(now) => {
                    let _ = self.watcher.unwatch(&root.source.path);
                    self.rewatch(root.source, now);
                }
                Answer::Empty | Answer::Absent | Answer::TimedOut => {
                    let _ = self.watcher.unwatch(&root.source.path);
                    self.unwatched.push(root.source);
                }
            }
        }
    }

    fn rewatch(&mut self, source: Source, id: RootId) {
        let root = source.path.clone();
        if self.watch_root(source, id) {
            self.changed.add_path(root);
        }
    }

    fn passes(&mut self, config: &Config, writer: &Writer, debounce: Duration) {
        let retry_due = !self.retry.is_empty() && Instant::now() >= self.retry_at;
        if !self.changed.is_empty() {
            let taken = mem::take(&mut self.changed);
            let again = self.pass(config, writer, taken);
            let backoff = !again.is_empty();
            self.retry.merge(again);
            if backoff && !retry_due {
                self.back_off(debounce);
            }
        }
        if retry_due {
            let taken = mem::take(&mut self.retry);
            let again = self.pass(config, writer, taken);
            if again.is_empty() {
                self.failures = 0;
            } else {
                self.retry.merge(again);
                self.back_off(debounce);
            }
        }
    }

    fn back_off(&mut self, debounce: Duration) {
        self.failures = self.failures.saturating_add(1);
        let wait = debounce.saturating_mul(1 << self.failures.min(10));
        self.retry_at = Instant::now() + wait.min(MAX_RETRY);
    }

    /// Runs one pass and returns what it left for a retry. Paths in a source that lost its watch
    /// are dropped, since the walk when it comes back covers them
    fn pass(&self, config: &Config, writer: &Writer, taken: Changed) -> Changed {
        let paths: Option<Vec<PathBuf>> = match &taken {
            Changed::All => None,
            Changed::Paths(paths) => Some(paths.iter().cloned().collect()),
        };
        match ingest::ingest_lane(config, writer, &self.scope, paths.as_deref()) {
            Ok(deferred) => Changed::Paths(
                deferred
                    .into_iter()
                    .filter(|path| {
                        !self
                            .unwatched
                            .iter()
                            .any(|source| path.starts_with(&source.path))
                    })
                    .collect(),
            ),
            Err(err) => {
                eprintln!("ingest: {err:#}");
                retry_set(&err, taken)
            }
        }
    }
}

/// What a failed pass retries. Unreadable files retry alone, even after a full walk. A missing
/// source is no failure, and the watcher walks it when it comes back
fn retry_set(err: &anyhow::Error, taken: Changed) -> Changed {
    if let Some(unreadable) = err.downcast_ref::<Unreadable>() {
        return Changed::Paths(unreadable.path_set());
    }
    taken
}

/// What the next pass reads: the paths events named, or everything after a rescan
enum Changed {
    All,
    Paths(BTreeSet<PathBuf>),
}

impl Default for Changed {
    fn default() -> Self {
        Self::Paths(BTreeSet::new())
    }
}

impl Changed {
    fn add_path(&mut self, path: PathBuf) {
        if let Self::Paths(paths) = self {
            paths.insert(path);
        }
    }

    fn add(&mut self, event: notify::Event) {
        // inotify reports every open and read. Only a close after a write can mean a change, and it
        // is the one signal for a writer that maps the file
        if let EventKind::Access(kind) = event.kind
            && kind != AccessKind::Close(AccessMode::Write)
        {
            return;
        }
        // A rescan means the watcher dropped events, so only a full walk is safe
        if event.need_rescan() || event.paths.is_empty() {
            *self = Self::All;
        }
        if let Self::Paths(paths) = self {
            paths.extend(event.paths);
        }
    }

    /// Puts a failed pass back, so events that came in during it stay
    fn merge(&mut self, other: Self) {
        match (&mut *self, other) {
            (Self::Paths(mine), Self::Paths(theirs)) => mine.extend(theirs),
            (this, _) => *this = Self::All,
        }
    }

    fn is_empty(&self) -> bool {
        matches!(self, Self::Paths(paths) if paths.is_empty())
    }
}
