//! The server's distill queue: a pushed session with new content gets one job once it has been idle,
//! and one worker turns the part no distill covered yet into learnings and the project's handoff,
//! under the load budget

use std::collections::{HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::config::Config;
use crate::ml::gpu::{Mode, Probe};
use crate::store::acl::{Access, AclDeny};
use crate::store::db::Writer;
use crate::text::entries::Learnings;
use crate::text::marks::without_summaries;
use crate::upkeep::distill::Client;
use crate::vault::session::{CHECKPOINT_SOURCE, external_id, find_in_raw};
use crate::vault::write::{Handoff, WriteDeny};
use crate::{
    text::frontmatter,
    vault::{reduce, write},
};

/// Checkpoint source for the session hash the last distill used
pub const DISTILLED: &str = "distilled";
/// Checkpoint source for the archive body the last distill covered: the SHA-256 of that part as
/// the hash, and its length in bytes in the mtime column
pub const DISTILLED_UPTO: &str = "distilled-upto";
/// How long a job waits when no distiller may run, or after a failed call
const RETRY: Duration = Duration::from_secs(60);
/// A job that fails this many times is dropped. The session stays archived in `raw/`
const ATTEMPTS: u32 = 3;
const AGENT: &str = "brain";

/// What runs the map step. A stub in tests, the load budget around `distill::Client` in the server
pub trait Distiller: Send + Sync {
    /// True when a call may run now. False keeps the job in the queue
    fn ready(&self) -> bool;
    fn map(&self, text: &str) -> Result<Learnings>;
}

/**
 * The load budget: nothing while another GPU job holds the yield lock, the
 * Ollama model only while it is loaded, and Anthropic whenever the network answers
 **/
pub struct Budget {
    client: Option<Client>,
    probe: Mutex<Probe>,
}

impl Budget {
    pub fn from_config(config: &Config) -> Self {
        let client = match Client::for_queue(config) {
            Ok(client) => Some(client),
            Err(err) => {
                eprintln!("distill: no distiller, jobs wait in the queue: {err:#}");
                None
            }
        };
        Self {
            client,
            probe: Mutex::new(Probe::new(&config.gpu)),
        }
    }
}

impl Distiller for Budget {
    fn ready(&self) -> bool {
        let Some(client) = &self.client else {
            return false;
        };
        let mode = self
            .probe
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .mode();
        if mode == Mode::Training {
            return false;
        }

        client.ready().unwrap_or(false)
    }

    fn map(&self, text: &str) -> Result<Learnings> {
        self.client.as_ref().context("no distiller")?.map_text(text)
    }
}

/// Whether the server knows every client that pushed the text a job covers. It keeps them in memory, so
/// it forgets them on a restart
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pushers {
    Known,
    /// The notes stay in the session's own project
    Forgotten,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Job {
    agent: String,
    id: String,
    attempts: u32,
    /// What every caller that pushed text of this job may write, which bounds the notes made from it
    access: Access,
    pushers: Pushers,
    /// The job runs once this passes. Each push of the session moves it to the end of the idle window
    due: Instant,
}

impl Job {
    fn key(&self) -> (String, String) {
        (self.agent.clone(), self.id.clone())
    }
}

#[derive(Default)]
struct Inner {
    jobs: Mutex<VecDeque<Job>>,
    /// The job the worker took last, whose text can still be undistilled
    running: Mutex<Option<Job>>,
    /// The sessions a distill of this process covered to their end. The checkpoints cannot tell, since
    /// their hashes come from the client
    settled: Mutex<HashSet<(String, String)>>,
    wake: Condvar,
    stop: AtomicBool,
    idle: Duration,
}

/**
 * The jobs waiting. A session waits in it at most once. The worker takes a job out before it runs
 * it, so a push during that run queues the session again and its new end is distilled too
 **/
#[derive(Clone, Default)]
pub struct Queue(Arc<Inner>);

impl Queue {
    /// A job runs once its session had no push for `idle`
    pub fn new(idle: Duration) -> Self {
        Self(Arc::new(Inner {
            idle,
            ..Inner::default()
        }))
    }

    fn running(&self) -> MutexGuard<'_, Option<Job>> {
        self.0
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn settled(&self) -> MutexGuard<'_, HashSet<(String, String)>> {
        self.0
            .settled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn jobs(&self) -> MutexGuard<'_, VecDeque<Job>> {
        self.0.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// False when the session already waits. Its job then waits a full idle window again.
    /// `before` is who pushed the text the session held. It counts only when no job has that text and
    /// no distill of this process covered it
    pub fn push(&self, agent: &str, id: &str, access: Access, before: Pushers) -> bool {
        let due = Instant::now() + self.0.idle;
        let mut jobs = self.jobs();
        if let Some(job) = jobs
            .iter_mut()
            .find(|job| job.agent == agent && job.id == id)
        {
            job.due = job.due.max(due);
            job.access = job.access.meet(&access);
            return false;
        }

        let mut job = Job {
            agent: agent.to_string(),
            id: id.to_string(),
            attempts: 0,
            access,
            pushers: before,
            due,
        };
        if let Some(running) = self.running().as_ref()
            && (&running.agent, &running.id) == (&job.agent, &job.id)
        {
            job.access = job.access.meet(&running.access);
            job.pushers = running.pushers;
        } else if self.settled().contains(&job.key()) {
            job.pushers = Pushers::Known;
        }
        jobs.push_back(job);
        self.0.wake.notify_all();
        true
    }

    /// Puts back a job that did not run. A newer push of the same session already covers it
    fn requeue(&self, job: Job) {
        let mut jobs = self.jobs();
        if let Some(queued) = jobs
            .iter_mut()
            .find(|queued| queued.agent == job.agent && queued.id == job.id)
        {
            queued.access = queued.access.meet(&job.access);
            if job.pushers == Pushers::Forgotten {
                queued.pushers = Pushers::Forgotten;
            }
            return;
        }

        jobs.push_front(job);
    }

    /// Takes out the first job that is due, waiting for one. None when the server stops
    fn take(&self) -> Option<Job> {
        let inner = &self.0;
        let mut jobs = self.jobs();
        *self.running() = None;
        loop {
            if inner.stop.load(Ordering::SeqCst) {
                return None;
            }

            let now = Instant::now();
            if let Some(at) = jobs.iter().position(|job| job.due <= now) {
                let job = jobs.remove(at);
                self.running().clone_from(&job);
                if let Some(job) = &job {
                    self.settled().remove(&job.key());
                }
                return job;
            }

            jobs = match jobs.iter().map(|job| job.due).min() {
                Some(due) => {
                    inner
                        .wake
                        .wait_timeout(jobs, due - now)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => inner
                    .wake
                    .wait(jobs)
                    .unwrap_or_else(PoisonError::into_inner),
            };
        }
    }

    /// The jobs waiting, not the one that runs
    pub fn len(&self) -> usize {
        self.jobs().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /**
     * Queues a session whose archive changed since its last distill. The collector already pushed
     * it, so a session the server never got, or one it distilled at this hash, queues nothing
     **/
    pub fn push_if_new(
        &self,
        writer: &Writer,
        agent: &str,
        id: &str,
        access: Access,
    ) -> Result<bool> {
        let key = external_id(agent, id);
        let pushed = writer.get_checkpoint(CHECKPOINT_SOURCE, &key)?;
        let Some(pushed) = pushed else {
            return Ok(false);
        };
        let distilled = writer.get_checkpoint(DISTILLED, &key)?;
        if distilled.is_some_and(|done| done.hash == pushed.hash) {
            return Ok(false);
        }

        Ok(self.push(agent, id, access, Pushers::Forgotten))
    }
}

/// The queue and its worker. Dropping it stops the worker, so the writer can shut down after it
pub struct Service {
    pub queue: Queue,
    _worker: Option<Worker>,
}

impl Service {
    pub fn start(config: &Config, writer: &Writer, distiller: Option<Arc<dyn Distiller>>) -> Self {
        let queue = Queue::new(Duration::from_secs(config.distill.idle_secs));
        let worker = distiller
            .map(|distiller| start(config.clone(), writer.clone(), queue.clone(), distiller));
        Self {
            queue,
            _worker: worker,
        }
    }
}

/// Stops the worker thread on drop, so the server's writer can shut down after it
pub struct Worker {
    queue: Queue,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.queue.0.stop.store(true, Ordering::SeqCst);
        self.queue.0.wake.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One worker, so the distiller sees one request at a time
pub fn start(
    config: Config,
    writer: Writer,
    queue: Queue,
    distiller: Arc<dyn Distiller>,
) -> Worker {
    let shared = queue.clone();
    let thread = thread::spawn(move || work(&config, &writer, &shared, distiller.as_ref()));
    Worker {
        queue,
        thread: Some(thread),
    }
}

fn work(config: &Config, writer: &Writer, queue: &Queue, distiller: &dyn Distiller) {
    while let Some(mut job) = queue.take() {
        if !distiller.ready() {
            queue.requeue(job);
            pause(queue);
            continue;
        }

        let result = distill_one(
            config,
            writer,
            distiller,
            (&job.access, job.pushers),
            (&job.agent, &job.id),
        );
        writer.record("distill", None, &result);
        if result.is_ok() {
            queue.settled().insert(job.key());
        }
        if let Err(err) = result {
            eprintln!("distill {}/{}: {err:#}", job.agent, job.id);
            job.attempts += 1;
            if job.attempts < ATTEMPTS {
                queue.requeue(job);
            }
            pause(queue);
        }
    }
}

/// Waits `RETRY`, or less when the server stops
fn pause(queue: &Queue) {
    let jobs = queue.jobs();
    if queue.0.stop.load(Ordering::SeqCst) {
        return;
    }

    let _ = queue.0.wake.wait_timeout(jobs, RETRY);
}

/**
 * Maps the part of one archived session that no distill covered yet, and writes what it found
 * through the writer: each learning appended to its topic's `entries.md`, and the project's
 * handoff replaced when the session named a state. A body whose covered part changed is mapped
 * whole. A note `access` may not write is left out and logged, and with a pusher the server
 * forgot so is every note outside the session's project
 **/
pub fn distill_one(
    config: &Config,
    writer: &Writer,
    distiller: &dyn Distiller,
    (access, pushers): (&Access, Pushers),
    (agent, id): (&str, &str),
) -> Result<()> {
    // The queue's gate: a configured agent's stream is no coding session. The batch walk has its own
    if config.session_agent(agent).is_some() {
        return Ok(());
    }

    let key = external_id(agent, id);
    let pushed = writer
        .get_checkpoint(CHECKPOINT_SOURCE, &key)?
        .context("the session was never pushed")?;
    let path = find_in_raw(config, agent, id).context("the session archive is missing")?;
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let body = frontmatter::split_raw(&text).map_or(text.as_str(), |(_, body)| body);
    let front = &text[..text.len() - body.len()];
    let covered = writer.get_checkpoint(DISTILLED_UPTO, &key)?;
    let covered = covered
        .as_ref()
        .and_then(|done| Some((done.hash.as_str(), usize::try_from(done.mtime).ok()?)));
    let (turns_at, done) = undistilled(body, covered);
    let (header, turns) = body.split_at(turns_at);
    let upto = (
        write::sha256_hex(turns.as_bytes()),
        i64::try_from(turns.len())?,
    );
    let fresh = format!("{}{}", &body[turns_at..done.start], &body[done.end..]);
    // Cut before the check, so an append that is only a compaction summary calls no model
    let fresh = without_summaries(&fresh);
    if fresh.trim().is_empty() {
        writer.set_checkpoint(DISTILLED_UPTO, &key, upto.0, upto.1)?;
        return writer.set_checkpoint(DISTILLED, &key, pushed.hash, pushed.mtime);
    }

    let learnings = distiller.map(&format!("{front}{header}{fresh}"))?;
    let doc = crate::parse(&path, &text);
    let session = reduce::session_ref(&path)?;
    let project = session.project.clone();
    let access = &if pushers == Pushers::Forgotten {
        access.meet(&Access::project(project.as_deref().unwrap_or_default()))
    } else {
        access.clone()
    };
    let run = format!(
        "save-{agent}-{id}-{}",
        &pushed.hash[..pushed.hash.len().min(12)]
    );
    reduce::reduce(writer, access, &run, &[(session, learnings.clone())])?;
    if let (Some(project), Some(body)) = (project, handoff_body(&learnings)) {
        let written = write::distilled_handoff(
            writer,
            access,
            Handoff {
                project,
                body,
                agent: AGENT.into(),
                session: id.to_string(),
                idempotency_key: format!("{run}-handoff"),
            },
            doc.created,
        );
        match written {
            Err(err) if err.is::<AclDeny>() || err.is::<WriteDeny>() => {
                eprintln!("handoff from {key} refused: {err:#}");
            }
            written => _ = written?,
        }
    }
    writer.set_checkpoint(DISTILLED_UPTO, &key, upto.0, upto.1)?;
    writer.set_checkpoint(DISTILLED, &key, pushed.hash, pushed.mtime)
}

/**
 * Where the turns start in `body` and which part of them a distill already covered. The title and
 * counts above the first turn change on every push, so only the turns are hashed. A checkpoint
 * from before that hashed `body[..len]` or the turns from the first `## `, so both are tried. The
 * covered range is empty at `turns_at` when no checkpoint matches. A block before the `## `
 * fallback base was never read by an old distill, so it stays outside the range
 **/
fn undistilled(body: &str, covered: Option<(&str, usize)>) -> (usize, Range<usize>) {
    let turn = |heading: &str| body.find(heading).map(|at| at + 1);
    let turns_at = [turn("\n## "), turn("\n### ")]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(body.len());
    let none = turns_at..turns_at;
    let Some((hash, len)) = covered else {
        return (turns_at, none);
    };
    let done = [Some(turns_at), turn("\n## "), Some(0)]
        .into_iter()
        .flatten()
        .find_map(|base| {
            let end = base.checked_add(len)?;
            let text = body.get(base..end)?;
            let start = base.max(turns_at);
            (write::sha256_hex(text.as_bytes()) == hash).then_some(start..end.max(start))
        })
        .unwrap_or(none);
    (turns_at, done)
}

/// The handoff in the shape agents write it. None when the session named no goal and no state
fn handoff_body(learnings: &Learnings) -> Option<String> {
    let goal = learnings.goal.trim();
    let state = learnings.state.trim();
    if goal.is_empty() && state.is_empty() {
        return None;
    }

    let mut body = String::new();
    for (label, text) in [
        ("Goal", goal),
        ("State", state),
        ("Next", learnings.next.trim()),
    ] {
        if !text.is_empty() {
            let _ = write!(body, "{label}: {text}\n\n");
        }
    }
    let open: Vec<&str> = learnings
        .open_threads
        .iter()
        .map(|item| item.trim())
        .filter(|item| !item.is_empty())
        .collect();
    if !open.is_empty() {
        let _ = write!(body, "Open questions: {}\n\n", open.join(" "));
    }
    body.push_str("Written by brain from the session transcript.\n");
    Some(body)
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;

    use super::*;
    use crate::{config, vault::write};

    /// Fails the test if the map step runs
    struct NoModel;

    impl Distiller for NoModel {
        fn ready(&self) -> bool {
            true
        }

        fn map(&self, text: &str) -> Result<Learnings> {
            Err(anyhow!("the model was called with {text}"))
        }
    }

    #[test]
    fn an_append_that_is_only_a_compaction_summary_calls_no_model() {
        let dir = tempfile::tempdir().unwrap();
        let (vault, data) = (dir.path().join("vault"), dir.path().join("data"));
        fs::create_dir_all(&vault).unwrap();
        let config = config::parse(&format!(
            "vault = \"{vault}\"\ndata_dir = \"{data}\"\n[[sources]]\nname = \"vault\"\npath = \"{vault}\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n",
            vault = vault.display(),
            data = data.display()
        ))
        .unwrap();
        let writer = Writer::open(&config).unwrap();
        let old = "# s\n\nturns: 1\n\n## user\n\nturn one\n";
        let file = config.raw_dir().join("claude/2026-11/s1.md");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            format!(
                "---\nname: s1\ntype: session\nscope: project\nproject: shop\n---\n{old}\n## summary at 2026-11-18T12:00:00Z\n\nSummary:\n1. Primary Request and Intent: none\n"
            ),
        )
        .unwrap();
        let key = external_id("claude", "s1");
        writer
            .set_checkpoint(CHECKPOINT_SOURCE, &key, "pushed".into(), 1)
            .unwrap();
        let covered = &old[old.find("## user").unwrap()..];
        writer
            .set_checkpoint(
                DISTILLED_UPTO,
                &key,
                hash(covered),
                i64::try_from(covered.len()).unwrap(),
            )
            .unwrap();

        distill_one(
            &config,
            &writer,
            &NoModel,
            (&Access::all(), Pushers::Known),
            ("claude", "s1"),
        )
        .unwrap();
        let done = writer.get_checkpoint(DISTILLED, &key).unwrap().unwrap();
        assert_eq!(done.hash, "pushed");
    }

    /// Finds a learning and a fact about the owner in every session, and names a state
    struct Finds;

    impl Distiller for Finds {
        fn ready(&self) -> bool {
            true
        }

        fn map(&self, _: &str) -> Result<Learnings> {
            Ok(Learnings {
                gotchas: vec!["The ibex cache needs a warm start".into()],
                facts: vec!["The owner likes ibexes".into()],
                goal: "Ship the ibex page".into(),
                ..Learnings::default()
            })
        }
    }

    #[test]
    fn a_distill_writes_only_the_notes_the_pusher_may_write() {
        for (access, private) in [(Access::project("shop"), false), (Access::all(), true)] {
            let dir = tempfile::tempdir().unwrap();
            let (vault, data) = (dir.path().join("vault"), dir.path().join("data"));
            fs::create_dir_all(vault.join("projects/shop")).unwrap();
            let config = config::parse(&format!(
                "vault = \"{vault}\"\ndata_dir = \"{data}\"\n[[sources]]\nname = \"vault\"\npath = \"{vault}\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n",
                vault = vault.display(),
                data = data.display()
            ))
            .unwrap();
            let handoff = vault.join("projects/shop/handoff.md");
            let owned =
                "---\nscope: global\nupdated: 2020-01-01T00:00:00Z\n---\n\nThe owner's plan\n";
            fs::write(&handoff, owned).unwrap();
            let writer = Writer::open(&config).unwrap();
            let file = config.raw_dir().join("claude/2026-11/s1.md");
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(
                &file,
                "---\nname: s1\ntype: session\nscope: project\nproject: shop\n---\n# s\n\n## user\n\nibex\n",
            )
            .unwrap();
            let key = external_id("claude", "s1");
            writer
                .set_checkpoint(CHECKPOINT_SOURCE, &key, "pushed".into(), 1)
                .unwrap();

            distill_one(
                &config,
                &writer,
                &Finds,
                (&access, Pushers::Known),
                ("claude", "s1"),
            )
            .unwrap();
            // A refused note ends the job, so the queue never runs it again
            let done = writer.get_checkpoint(DISTILLED, &key).unwrap().unwrap();
            assert_eq!(done.hash, "pushed");
            assert!(
                vault
                    .join("projects/shop/learnings/gotchas/entries.md")
                    .exists()
            );
            let personal = fs::read_dir(vault.join("personal")).is_ok();
            assert_eq!(personal, private);
            let kept = fs::read_to_string(&handoff).unwrap() == owned;
            assert_eq!(kept, !private);
        }
    }

    #[test]
    fn a_job_of_two_pushers_writes_only_what_both_may() {
        let queue = Queue::default();
        queue.push("claude", "s1", Access::all(), Pushers::Known);
        queue.push("claude", "s1", Access::project("shop"), Pushers::Known);
        queue.push("claude", "s1", Access::all(), Pushers::Known);
        let job = queue.take().unwrap();
        assert_eq!(job.access, Access::project("shop"));
        queue.push("claude", "s1", Access::all(), Pushers::Known);
        queue.requeue(job);
        assert_eq!(queue.take().unwrap().access, Access::project("shop"));
    }

    #[test]
    fn a_pusher_is_forgotten_only_when_no_job_has_the_text() {
        let queue = Queue::default();
        queue.push("claude", "s1", Access::project("shop"), Pushers::Known);
        let job = queue.take().unwrap();
        // The text of the job that runs is not distilled yet, and its pusher is known
        queue.push("claude", "s1", Access::all(), Pushers::Forgotten);
        let next = queue.take().unwrap();
        assert_eq!((next.access, next.pushers), (job.access, Pushers::Known));

        queue.push("claude", "s2", Access::all(), Pushers::Forgotten);
        let forgot = queue.take().unwrap();
        assert_eq!(forgot.pushers, Pushers::Forgotten);
        queue.push("claude", "s2", Access::all(), Pushers::Known);
        queue.requeue(forgot);
        let forgot = queue.take().unwrap();
        assert_eq!(forgot.pushers, Pushers::Forgotten);

        // A finished distill leaves no text behind, and the next one that fails for good does
        queue.settled().insert(forgot.key());
        queue.push("claude", "s1", Access::all(), Pushers::Known);
        queue.take().unwrap();
        for before in [Pushers::Known, Pushers::Forgotten] {
            queue.push("claude", "s2", Access::all(), Pushers::Forgotten);
            assert_eq!(queue.take().unwrap().pushers, before);
            queue.push("claude", "s1", Access::all(), Pushers::Known);
            queue.take().unwrap();
        }
    }

    #[test]
    fn a_session_waits_in_the_queue_once() {
        let queue = Queue::default();
        let push = |id: &str| queue.push("claude", id, Access::all(), Pushers::Known);
        assert!(push("s1"));
        assert!(!push("s1"));
        assert!(push("s2"));
        assert_eq!(queue.len(), 2);
    }

    const BODY: &str = "# A session\n\n2 turns\n\n## user\n\nturn one\n\n## user\n\nturn two\n";

    fn hash(text: &str) -> String {
        write::sha256_hex(text.as_bytes())
    }

    fn fresh(body: &str, turns_at: usize, done: Range<usize>) -> String {
        format!("{}{}", &body[turns_at..done.start], &body[done.end..])
    }

    #[test]
    fn a_checkpoint_of_the_turns_maps_only_new_turns() {
        let at = BODY.find("## user").unwrap();
        let one = &BODY[at..=BODY.find("\n## user\n\nturn two").unwrap()];
        let (turns_at, done) = undistilled(BODY, Some((&hash(one), one.len())));
        assert_eq!(turns_at, at);
        assert_eq!(fresh(BODY, turns_at, done), "## user\n\nturn two\n");
    }

    #[test]
    fn a_checkpoint_written_by_the_old_body_hash_maps_only_new_turns() {
        let old = &BODY[..=BODY.find("\n## user\n\nturn two").unwrap()];
        let (turns_at, done) = undistilled(BODY, Some((&hash(old), old.len())));
        assert_eq!(fresh(BODY, turns_at, done), "## user\n\nturn two\n");
    }

    #[test]
    fn an_unknown_checkpoint_maps_the_whole_session() {
        let (turns_at, done) = undistilled(BODY, Some((&hash("other"), 5)));
        assert!(fresh(BODY, turns_at, done).starts_with("## user\n\nturn one"));
    }

    #[test]
    fn a_session_that_starts_with_a_tool_block_is_distilled() {
        let body = "# A session\n\n1 turn\n\n### tool: bash\n\nls the build dir\n";
        let (turns_at, done) = undistilled(body, None);
        assert!(body[turns_at..].starts_with("### tool: bash"), "{body}");
        assert!(fresh(body, turns_at, done).contains("ls the build dir"));

        // The empty checkpoint the old split recorded maps the tool turn too
        let (turns_at, done) = undistilled(body, Some((&hash(""), 0)));
        assert!(fresh(body, turns_at, done).contains("ls the build dir"));
    }

    #[test]
    fn a_checkpoint_from_the_old_split_still_maps_a_tool_block_before_the_first_turn() {
        let body = "# A session\n\n2 turns\n\n### tool: bash\n\nls the build dir\n\n## user\n\nturn one\n\n## user\n\nturn two\n";
        let at = body.find("\n## user").unwrap() + 1;
        let one = &body[at..=body.find("\n## user\n\nturn two").unwrap()];
        let (turns_at, done) = undistilled(body, Some((&hash(one), one.len())));
        assert!(body[turns_at..].starts_with("### tool: bash"), "{body}");
        let text = fresh(body, turns_at, done);
        assert!(text.contains("ls the build dir"), "{text}");
        assert!(text.contains("turn two"), "{text}");
        assert!(!text.contains("turn one"), "{text}");
    }

    #[test]
    fn the_handoff_body_needs_a_goal_or_a_state() {
        assert_eq!(handoff_body(&Learnings::default()), None);
        let body = handoff_body(&Learnings {
            goal: "ship the login form".into(),
            state: "tests pass".into(),
            next: "open the PR".into(),
            open_threads: vec!["Update the README?".into()],
            ..Learnings::default()
        })
        .unwrap();
        assert!(body.starts_with("Goal: ship the login form\n\nState: tests pass\n\nNext: open the PR\n\nOpen questions: Update the README?\n\n"), "{body}");
    }

    #[test]
    fn a_configured_agents_session_is_never_distilled() {
        let dir = tempfile::tempdir().unwrap();
        let (vault, data) = (dir.path().join("vault"), dir.path().join("data"));
        fs::create_dir_all(&vault).unwrap();
        let config = config::parse(&format!(
            "vault = \"{vault}\"\ndata_dir = \"{data}\"\n[[sources]]\nname = \"vault\"\npath = \"{vault}\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n[[session_agents]]\nname = \"screen\"\nscope = \"personal\"\n",
            vault = vault.display(),
            data = data.display()
        ))
        .unwrap();
        let writer = Writer::open(&config).unwrap();
        let file = config.raw_dir().join("screen/2026-12/hour-1.md");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            "---\nname: hour-1\ntype: session\nscope: personal\nproject: shop\n---\n# Screen\n\n## user\n\nwe decided to ship on Friday\n",
        )
        .unwrap();
        let key = external_id("screen", "hour-1");
        writer
            .set_checkpoint(CHECKPOINT_SOURCE, &key, "pushed".into(), 1)
            .unwrap();

        // NoModel fails the test when the map step runs
        distill_one(
            &config,
            &writer,
            &NoModel,
            (&Access::all(), Pushers::Known),
            ("screen", "hour-1"),
        )
        .unwrap();
        assert!(writer.get_checkpoint(DISTILLED, &key).unwrap().is_none());
    }
}
