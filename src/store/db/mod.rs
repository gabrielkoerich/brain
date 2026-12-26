mod embed;
mod git;
mod query;
mod rows;
mod run;
#[cfg(test)]
mod tests;

use std::fmt::{Display, Formatter};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use std::{env, error, fmt, fs};

use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use self::embed::load_of;
use self::query::{Asked, QueryCache, query_loop, rerank_loop};
pub use self::query::{PendingVector, QueryVector};
pub use self::rows::{INSERT_LINK, delete_token_beside_server, put_token_beside_server};
pub(crate) use self::rows::{
    insert_event, list_checkpoints, move_dst, read_checkpoint, remove_doc, replace_chunks,
    write_doc, write_links,
};
use self::run::writer_loop;
use crate::config::Config;
use crate::ml::device::Device;
use crate::ml::embed::{Embedder, GemmaEmbedder};
use crate::ml::gpu::{self, Mode, Probe};
use crate::ml::rerank::{self, ModelReranker, Reranker};
use crate::store::catalog::{Changed, Keeper};
use crate::store::fts::WAL_LIMIT;
pub use crate::store::graph::Link;
use crate::store::jobs::{
    self, Devices, Findings, HealthReport, Jobs, Outcome, Recorded, SearchLog, SearchRecord,
    SearchesView,
};
use crate::store::offsets::OFFSETS;
use crate::store::scrub::{self, CLAIMS};
use crate::store::sqlite::{Db, MIGRATIONS, lock_writer, open_reader};
use crate::store::tasks::Tasks;
use crate::store::{fts, split, vector};
use crate::text::meta::Meta;
use crate::text::props::Props;

/// How often an idle or paused writer rechecks the GPU
const PAUSE_POLL: Duration = Duration::from_millis(200);

/// Embedded chunks commit together, so the backlog costs one transaction per batch
const VECTOR_BATCH: usize = 64;

#[derive(Clone, Debug)]
pub struct Doc {
    pub path: String,
    pub hash: String,
    pub rev: i64,
    pub title: String,
    pub doc_type: String,
    pub scope: String,
    pub project: Option<String>,
    pub status: String,
    pub created: Option<String>,
    pub updated: Option<String>,
    pub agent: Option<String>,
    pub source: Option<String>,
    pub name: Option<String>,
    pub always: bool,
    pub props: Props,
}

#[derive(Clone, Debug)]
pub struct Chunk {
    pub ordinal: i64,
    pub heading: Option<String>,
    pub text: String,
    /// Byte offset in the file the doc came from, when known
    pub start: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryVectors {
    pub model: String,
    pub dim: i32,
    pub rows: Vec<(i64, Vec<i8>)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    pub hash: String,
    pub mtime: i64,
}

struct Upsert {
    db: Db,
    doc: Doc,
    chunks: Vec<Chunk>,
    links: Vec<Link>,
    tasks: Tasks,
    event: Option<(String, String)>,
    /// Refuse the doc with `RowMoved` when the row is already at its rev or past it
    keep_newer: bool,
    reply: mpsc::Sender<Result<i64>>,
}

/// A write changed the row after an ingest pass read the file, so the text the pass holds is old
#[derive(Debug)]
pub(crate) struct RowMoved;

impl Display for RowMoved {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("the row changed since its file was read")
    }
}

impl error::Error for RowMoved {}

struct Pending {
    db: Db,
    chunk_id: i64,
    text: String,
    /// The doc's title and the chunk's heading, which the embedder puts in the model's title slot
    title: String,
}

/// Vectors embedded since the last commit, all for one database
struct Batch {
    db: Db,
    rows: Vec<(i64, String, Vec<i8>)>,
    started: Instant,
}

enum Command {
    Upsert(Box<Upsert>),
    Delete {
        db: Db,
        path: String,
        reply: mpsc::Sender<Result<Option<i64>>>,
    },
    SetLinks {
        db: Db,
        src: i64,
        links: Vec<Link>,
        reply: mpsc::Sender<Result<()>>,
    },
    SetMeta {
        db: Db,
        doc_id: i64,
        meta: Meta,
        reply: mpsc::Sender<Result<()>>,
    },
    ReplaceDst {
        from: String,
        to: String,
        reply: mpsc::Sender<Result<()>>,
    },
    LogQuery {
        query: String,
        args: String,
        hit_count: i64,
        reply: mpsc::Sender<Result<()>>,
    },
    LogEvent {
        db: Db,
        kind: String,
        payload: String,
        reply: mpsc::Sender<Result<()>>,
    },
    PutToken {
        client: String,
        hash: String,
        expires: Option<String>,
        reply: mpsc::Sender<Result<()>>,
    },
    DeleteToken {
        client: String,
        reply: mpsc::Sender<Result<bool>>,
    },
    TouchToken {
        hash: String,
        reply: mpsc::Sender<Result<()>>,
    },
    GetCheckpoint {
        source: String,
        external_id: String,
        reply: mpsc::Sender<Result<Option<Checkpoint>>>,
    },
    SetCheckpoint {
        source: String,
        external_id: String,
        hash: String,
        mtime: i64,
        reply: mpsc::Sender<Result<()>>,
    },
    GetKey {
        key: String,
        reply: mpsc::Sender<Result<Option<(String, String)>>>,
    },
    PutKey {
        key: String,
        kind: String,
        result: String,
        reply: mpsc::Sender<Result<()>>,
    },
    Apply {
        job: Box<dyn Apply>,
        reply: mpsc::Sender<Result<Written>>,
    },
    /// Starts the claim scrub, which never waits on the reply
    Scrub,
    Optimize,
    FlushGit {
        reply: mpsc::Sender<Result<()>>,
    },
    LogUse {
        path: String,
        kind: String,
        reply: mpsc::Sender<Result<()>>,
    },
    /// Wakes a writer waiting on its queue, so it sees `stop` while a clone keeps the queue open
    Stop,
}

enum RerankJob {
    SetMode(Mode),
    Score {
        query: String,
        docs: Vec<String>,
        deadline: Instant,
        reply: mpsc::Sender<Result<Option<Vec<f32>>>>,
    },
}

/// A query embed for the query thread
struct QueryJob {
    text: String,
    reply: mpsc::Sender<Result<Option<Vec<i8>>>>,
}

/// The embedder and the GPU probe. The writer takes them for each chunk group, the query thread for each query
struct Models {
    embedder: Option<Box<dyn Embedder>>,
    gpu: Option<Probe>,
    /// The mode the rerank thread was last told
    rerank_mode: Option<Mode>,
}

fn lock_models(models: &Mutex<Models>) -> MutexGuard<'_, Models> {
    models.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Borrowed state for one write, on the writer thread
pub struct ApplyCx<'a> {
    pub index: &'a Connection,
    pub personal: &'a Connection,
    pub config: Option<&'a Config>,
}

/// Everything the writer thread owns for its lifetime
struct LoopState {
    index: Connection,
    personal: Connection,
    keeper: Keeper,
    rx: mpsc::Receiver<Command>,
    models: Arc<Mutex<Models>>,
    /// Query embeds sent and not yet done. The writer starts no chunk group while one waits
    waiting: Arc<AtomicUsize>,
    rerank_tx: Option<mpsc::Sender<RerankJob>>,
    /// Set by the rerank thread while its model sits in GPU memory
    rerank_cuda: Arc<AtomicBool>,
    /// Set by the writer loop while an ML job holds the GPU, read by every rerank caller
    training: Arc<AtomicBool>,
    /// Set by each rerank call, so the writer checks the GPU at the busy interval
    reranked: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    closing: Arc<AtomicBool>,
    config: Option<Config>,
    jobs: Arc<Jobs>,
    commands: Arc<AtomicUsize>,
}

/// Everything the query thread owns for its lifetime
struct QueryState {
    rx: mpsc::Receiver<QueryJob>,
    models: Arc<Mutex<Models>>,
    waiting: Arc<AtomicUsize>,
    rerank_tx: Option<mpsc::Sender<RerankJob>>,
    rerank_cuda: Arc<AtomicBool>,
    training: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    queries: Arc<QueryCache>,
    jobs: Arc<Jobs>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Written {
    pub id: String,
    pub path: String,
    pub rev: i64,
    pub status: String,
    pub scope: String,
    pub project: Option<String>,
    pub superseded: Vec<String>,
}

pub struct ApplyOut {
    pub result: Result<Written>,
    pub embeds: Vec<(Db, i64)>,
    pub changed: bool,
}

pub trait Apply: Send + Sync {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut;
}

/// What `Writer::warm_embedder` embeds
const WARM_QUERY: &str = "warm";

/// A job gave up because the server is stopping, so it did not run and counts as not run
#[derive(Debug)]
pub struct Stopped;

impl Display for Stopped {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "brain is stopping")
    }
}

impl error::Error for Stopped {}

/// Read-only connections to both databases, so a job plans its work off the writer thread
pub struct Readers {
    pub index: Connection,
    pub personal: Connection,
}

impl Readers {
    pub fn open(config: &Config) -> Result<Self> {
        Ok(Self {
            index: open_reader(&config.index_db())?,
            personal: open_reader(&config.personal_db())?,
        })
    }

    pub fn cx<'a>(&'a self, config: &'a Config) -> ApplyCx<'a> {
        ApplyCx {
            index: &self.index,
            personal: &self.personal,
            config: Some(config),
        }
    }
}

pub struct Writer {
    tx: Option<mpsc::Sender<Command>>,
    /// A search reranks through this, never through the writer queue, so a busy writer cannot delay it
    rerank_tx: Option<mpsc::Sender<RerankJob>>,
    /// A search embeds its query through this, never through the writer queue
    query_tx: Option<mpsc::Sender<QueryJob>>,
    waiting: Arc<AtomicUsize>,
    /// True while an ML job holds the GPU, as of the writer's last check
    training: Arc<AtomicBool>,
    /// The ML jobs' lock, tested by every rerank because the flag above is only as fresh as the writer's last check
    yield_lock: Option<PathBuf>,
    reranked: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    rerank: Option<thread::JoinHandle<()>>,
    query: Option<thread::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    /// Set when the server stops, so long jobs end between batches and the backlog stays queued
    closing: Arc<AtomicBool>,
    /// One per handle, so shutdown can tell whether a job still holds a clone
    owners: Arc<()>,
    config: Option<Arc<Config>>,
    jobs: Arc<Jobs>,
    queries: Arc<QueryCache>,
    /// Commands the writer thread ran, for tests that count writer round trips
    commands: Arc<AtomicUsize>,
}

impl Writer {
    pub fn spawn(index_path: &Path, personal_path: &Path) -> Result<Self> {
        Self::spawn_with(index_path, personal_path, None, None, None)
    }

    pub fn spawn_with(
        index_path: &Path,
        personal_path: &Path,
        embedder: Option<Box<dyn Embedder>>,
        reranker: Option<Box<dyn Reranker>>,
        gpu: Option<Probe>,
    ) -> Result<Self> {
        Self::spawn_full(index_path, personal_path, embedder, reranker, gpu, None)
    }

    pub fn spawn_configured(
        config: &Config,
        embedder: Option<Box<dyn Embedder>>,
        reranker: Option<Box<dyn Reranker>>,
        gpu: Option<Probe>,
    ) -> Result<Self> {
        Self::spawn_full(
            &config.index_db(),
            &config.personal_db(),
            embedder,
            reranker,
            gpu,
            Some(config.clone()),
        )
    }

    pub fn open(config: &Config) -> Result<Self> {
        Self::spawn_configured(config, None, None, None)
    }

    /// Embeds but never reranks, so a short `ingest` does not wait on the reranker's start load
    pub fn open_ingest(config: &Config) -> Result<Self> {
        let device = Device::auto();
        let embedder = GemmaEmbedder::new(device, config.gpu.embed_bytes())
            .with_cuda_batch(config.gpu.embed_batch);
        Self::spawn_configured(
            config,
            Some(Box::new(embedder)),
            None,
            Some(Probe::new(&config.gpu)),
        )
    }

    pub fn open_embedding(config: &Config) -> Result<Self> {
        create_vault(config)?;
        let device = Device::auto();
        let embedder = GemmaEmbedder::new(device, config.gpu.embed_bytes())
            .with_cuda_batch(config.gpu.embed_batch);
        Self::spawn_configured(
            config,
            Some(Box::new(embedder)),
            Some(Box::new(configured_reranker(config, device))),
            Some(Probe::new(&config.gpu)),
        )
    }

    fn spawn_full(
        index_path: &Path,
        personal_path: &Path,
        embedder: Option<Box<dyn Embedder>>,
        reranker: Option<Box<dyn Reranker>>,
        mut gpu: Option<Probe>,
        config: Option<Config>,
    ) -> Result<Self> {
        let lock = lock_writer(index_path)?;
        let yield_lock = gpu
            .as_ref()
            .and_then(|gpu| gpu.yield_lock())
            .map(Path::to_path_buf);
        let changed = (Changed::default(), Changed::default());
        let index = open_write(index_path, Arc::clone(&changed.0))?;
        let personal = open_write(personal_path, Arc::clone(&changed.1))?;
        let keeper = Keeper::open(config.as_ref(), index_path, changed);
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let mut embedder = embedder;
        if let Some(embedder) = embedder.as_mut() {
            embedder.bind_stop(Arc::clone(&stop));
        }
        let jobs = Arc::new(Jobs::default());
        if let Some(config) = &config
            && let Some(path) = jobs::search_log_path(config, env::var_os("BRAIN_SEARCH_LOG"))
        {
            let max = config.search.log_max_mb.saturating_mul(1024 * 1024);
            // A log that cannot open costs the log, never the writer
            match SearchLog::open(path, max) {
                Ok(log) => jobs.set_search_log(log),
                Err(err) => eprintln!("search log: {err:#}"),
            }
        }
        let rerank_cuda = Arc::new(AtomicBool::new(false));
        let training = Arc::new(AtomicBool::new(false));
        let reranked = Arc::new(AtomicBool::new(false));
        let mut rerank = None;
        let rerank_tx = match reranker {
            Some(mut reranker) => {
                reranker.bind_stop(Arc::clone(&stop));
                // The warm at thread start must not load onto a card an ML job holds
                if let Some(gpu) = gpu.as_mut() {
                    let mode = gpu.mode();
                    reranker.set_mode(mode);
                    training.store(mode == Mode::Training, Ordering::SeqCst);
                }
                let (job_tx, job_rx) = mpsc::channel();
                let stop_for_rerank = Arc::clone(&stop);
                let jobs_for_rerank = Arc::clone(&jobs);
                let cuda_for_rerank = Arc::clone(&rerank_cuda);
                let handle = thread::Builder::new()
                    .name("brain-rerank".into())
                    .spawn(move || {
                        rerank_loop(
                            reranker,
                            &job_rx,
                            &stop_for_rerank,
                            &jobs_for_rerank,
                            &cuda_for_rerank,
                        );
                    })
                    .context("spawn rerank thread")?;
                rerank = Some(handle);
                Some(job_tx)
            }
            None => None,
        };
        let jobs_for_thread = Arc::clone(&jobs);
        let queries = Arc::new(QueryCache::default());
        let has_embedder = embedder.is_some();
        if let Some(embedder) = embedder.as_deref() {
            jobs.set_model(embedder.model_name(), embedder.dim());
            jobs.set_embedder(load_of(embedder));
        }
        let models = Arc::new(Mutex::new(Models {
            embedder,
            gpu,
            rerank_mode: None,
        }));
        let waiting = Arc::new(AtomicUsize::new(0));
        let mut query = None;
        let query_tx = if has_embedder {
            let (query_tx, query_rx) = mpsc::channel();
            let state = QueryState {
                rx: query_rx,
                models: Arc::clone(&models),
                waiting: Arc::clone(&waiting),
                rerank_tx: rerank_tx.clone(),
                rerank_cuda: Arc::clone(&rerank_cuda),
                training: Arc::clone(&training),
                stop: Arc::clone(&stop),
                queries: Arc::clone(&queries),
                jobs: Arc::clone(&jobs),
            };
            let handle = thread::Builder::new()
                .name("brain-query".into())
                .spawn(move || query_loop(state))
                .context("spawn query thread")?;
            query = Some(handle);
            Some(query_tx)
        } else {
            None
        };
        let waiting_for_thread = Arc::clone(&waiting);
        let stop_for_thread = Arc::clone(&stop);
        let rerank_tx_for_loop = rerank_tx.clone();
        let training_for_thread = Arc::clone(&training);
        let reranked_for_thread = Arc::clone(&reranked);
        let closing = Arc::new(AtomicBool::new(false));
        let closing_for_thread = Arc::clone(&closing);
        let shared_config = config.clone().map(Arc::new);
        let commands = Arc::new(AtomicUsize::new(0));
        let commands_for_thread = Arc::clone(&commands);
        let handle = thread::Builder::new()
            .name("brain-writer".into())
            .spawn(move || {
                // The lock lives as long as the thread that writes
                let _lock = lock;
                writer_loop(LoopState {
                    index,
                    personal,
                    keeper,
                    rx,
                    models,
                    waiting: waiting_for_thread,
                    rerank_tx: rerank_tx_for_loop,
                    rerank_cuda,
                    training: training_for_thread,
                    reranked: reranked_for_thread,
                    stop: stop_for_thread,
                    closing: closing_for_thread,
                    config,
                    jobs: jobs_for_thread,
                    commands: commands_for_thread,
                });
            })
            .context("spawn writer thread")?;
        Ok(Self {
            tx: Some(tx),
            rerank_tx,
            query_tx,
            waiting,
            training,
            yield_lock,
            reranked,
            handle: Some(handle),
            rerank,
            query,
            stop,
            closing,
            owners: Arc::new(()),
            config: shared_config,
            jobs,
            queries,
            commands,
        })
    }

    #[cfg(test)]
    pub fn commands(&self) -> usize {
        self.commands.load(Ordering::SeqCst)
    }

    /**
     * A writer with no thread, for a read beside a running server. It writes nothing: the query
     * and use logs are dropped, and there is no query vector and no rerank, so a search ranks by
     * keywords. Any other write fails with "writer stopped"
     **/
    pub fn reader_only() -> Self {
        Self {
            tx: None,
            rerank_tx: None,
            query_tx: None,
            waiting: Arc::new(AtomicUsize::new(0)),
            training: Arc::new(AtomicBool::new(false)),
            yield_lock: None,
            reranked: Arc::new(AtomicBool::new(false)),
            handle: None,
            rerank: None,
            query: None,
            stop: Arc::new(AtomicBool::new(false)),
            closing: Arc::new(AtomicBool::new(false)),
            owners: Arc::new(()),
            config: None,
            jobs: Arc::new(Jobs::default()),
            queries: Arc::new(QueryCache::default()),
            commands: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[cfg(test)]
    pub fn jobs(&self) -> &Arc<Jobs> {
        &self.jobs
    }

    /// Records how a run of a background job, or of one part of it, ended, for `/health`
    pub fn record<'a>(
        &self,
        job: &'static str,
        part: Option<&str>,
        outcome: impl Into<Outcome<'a>>,
    ) {
        self.jobs.record(job, part, outcome.into());
    }

    /// Records what a pass of a background job found beside its outcome, for `/health`
    pub fn record_findings(&self, job: &'static str, findings: &Findings<'_>) {
        self.jobs.record_findings(job, findings);
    }

    /// Counts a search that ran to its end and returns what its slow line names
    pub fn record_search(&self, search: &SearchRecord<'_>) -> Recorded {
        self.jobs.record_search(search)
    }

    /// The searches since the start, as `/health` shows them
    pub fn searches(&self) -> SearchesView {
        self.jobs.searches()
    }

    pub fn devices(&self) -> Devices {
        self.jobs.devices()
    }

    /// The `/health` report from the jobs of this writer, the index and the rates file
    pub fn health_report(
        &self,
        conn: &Connection,
        personal: &Connection,
        data_dir: &Path,
        indexing: &AtomicBool,
    ) -> Result<HealthReport> {
        jobs::report(&self.jobs, conn, personal, data_dir, indexing)
    }

    /// False for a writer that never embeds a query, so its searches run on keywords by design
    pub fn has_embedder(&self) -> bool {
        self.query_tx.is_some()
    }

    /// Tells every job to stop at its next batch, and the writer to leave its backlog queued
    pub fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
    }

    pub fn closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    /// Fails with `Stopped` once `close` ran
    pub fn check_open(&self) -> Result<()> {
        if self.closing() {
            return Err(Stopped.into());
        }

        Ok(())
    }

    /// The flag `close` sets, for a loop that runs off the writer
    pub fn closing_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.closing)
    }

    /// No clone of this writer is left, so dropping it ends the writer thread at once
    pub fn sole(&self) -> bool {
        Arc::strong_count(&self.owners) == 1
    }

    /**
     * Stops the writer, query and rerank threads, also while a clone lives, and waits at most `wait`
     * for them to drop their models. A process that exits with a thread inside ONNX Runtime races its
     * static destructors, which is how a stop left a core dump. A clone's next call fails with
     * "writer stopped". Returns whether every thread ended in time
     **/
    pub fn shutdown(mut self, wait: Duration) -> bool {
        self.closing.store(true, Ordering::SeqCst);
        self.stop.store(true, Ordering::SeqCst);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Command::Stop);
        }
        self.rerank_tx.take();
        self.query_tx.take();
        let deadline = Instant::now() + wait;
        let mut ended = true;
        for (name, handle) in [
            ("writer", self.handle.take()),
            ("query", self.query.take()),
            ("rerank", self.rerank.take()),
        ] {
            let Some(handle) = handle else {
                continue;
            };
            while !handle.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                eprintln!("shutdown: the {name} thread is still running");
                ended = false;
            }
        }
        ended
    }

    pub fn upsert_doc(
        &self,
        db: Db,
        doc: Doc,
        chunks: Vec<Chunk>,
        links: Vec<Link>,
    ) -> Result<i64> {
        self.upsert_doc_event(db, doc, chunks, links, None)
    }

    pub fn upsert_doc_event(
        &self,
        db: Db,
        doc: Doc,
        chunks: Vec<Chunk>,
        links: Vec<Link>,
        event: Option<(String, String)>,
    ) -> Result<i64> {
        self.send_upsert(|reply| Upsert {
            db,
            doc,
            chunks,
            links,
            tasks: Tasks::default(),
            event,
            keep_newer: false,
            reply,
        })
    }

    /// Ingest sets links after every doc is in, so they resolve to rows written later. It fails with
    /// `RowMoved` when a write changed the row since the pass read it
    pub fn upsert_doc_tasks(
        &self,
        db: Db,
        doc: Doc,
        chunks: Vec<Chunk>,
        tasks: Tasks,
        event: Option<(String, String)>,
    ) -> Result<i64> {
        self.send_upsert(|reply| Upsert {
            db,
            doc,
            chunks,
            links: Vec::new(),
            tasks,
            event,
            keep_newer: true,
            reply,
        })
    }

    fn send_upsert(&self, upsert: impl FnOnce(mpsc::Sender<Result<i64>>) -> Upsert) -> Result<i64> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .context("writer stopped")?
            .send(Command::Upsert(Box::new(upsert(reply))))
            .context("writer stopped")?;
        rx.recv().context("writer stopped")?
    }

    pub fn delete_doc(&self, db: Db, path: &str) -> Result<Option<i64>> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .context("writer stopped")?
            .send(Command::Delete {
                db,
                path: path.to_string(),
                reply,
            })
            .context("writer stopped")?;
        rx.recv().context("writer stopped")?
    }

    pub fn set_links(&self, db: Db, src: i64, links: Vec<Link>) -> Result<()> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .context("writer stopped")?
            .send(Command::SetLinks {
                db,
                src,
                links,
                reply,
            })
            .context("writer stopped")?;
        rx.recv().context("writer stopped")?
    }

    pub fn set_meta(&self, db: Db, doc_id: i64, meta: Meta) -> Result<()> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .context("writer stopped")?
            .send(Command::SetMeta {
                db,
                doc_id,
                meta,
                reply,
            })
            .context("writer stopped")?;
        rx.recv().context("writer stopped")?
    }

    pub fn replace_dst(&self, from: &str, to: &str) -> Result<()> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .context("writer stopped")?
            .send(Command::ReplaceDst {
                from: from.to_string(),
                to: to.to_string(),
                reply,
            })
            .context("writer stopped")?;
        rx.recv().context("writer stopped")?
    }

    /// Queues the query log row and returns at once. The writer may be deep in a backlog batch,
    /// and a search must not wait for it to write its own log
    pub fn log_query(&self, query: &str, args: &str, hit_count: i64) -> Result<()> {
        let (reply, _rx) = mpsc::channel();
        let Some(tx) = self.tx.as_ref() else {
            return Ok(());
        };
        tx.send(Command::LogQuery {
            query: query.to_string(),
            args: args.to_string(),
            hit_count,
            reply,
        })
        .context("writer stopped")?;
        Ok(())
    }

    pub fn log_event(&self, db: Db, kind: &str, payload: &str) -> Result<()> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .context("writer stopped")?
            .send(Command::LogEvent {
                db,
                kind: kind.to_string(),
                payload: payload.to_string(),
                reply,
            })
            .context("writer stopped")?;
        rx.recv().context("writer stopped")?
    }

    /// `expires` is an SQLite date modifier such as `+3600 seconds`, `None` for a token that never expires
    pub fn put_token(&self, client: &str, hash: &str, expires: Option<&str>) -> Result<()> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .context("writer stopped")?
            .send(Command::PutToken {
                client: client.to_string(),
                hash: hash.to_string(),
                expires: expires.map(str::to_string),
                reply,
            })
            .context("writer stopped")?;
        rx.recv().context("writer stopped")?
    }

    /// False when the client had no token
    pub fn delete_token(&self, client: &str) -> Result<bool> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .context("writer stopped")?
            .send(Command::DeleteToken {
                client: client.to_string(),
                reply,
            })
            .context("writer stopped")?;
        rx.recv().context("writer stopped")?
    }

    /// Queues the token's last use and returns at once, like `log_query`. A lost one only leaves
    /// the day of the previous use
    pub fn touch_token(&self, hash: &str) -> Result<()> {
        let (reply, _rx) = mpsc::channel();
        let Some(tx) = self.tx.as_ref() else {
            return Ok(());
        };
        tx.send(Command::TouchToken {
            hash: hash.to_string(),
            reply,
        })
        .context("writer stopped")?;
        Ok(())
    }

    #[cfg(test)]
    pub fn has_query_vector(&self, text: &str) -> bool {
        self.queries.get(text).is_some()
    }

    /// Loads the embedder ahead of the first search, through a query embed nobody waits for. It
    /// checks the GPU like any query, so it loads on the CPU while an ML job holds the card
    pub fn warm_embedder(&self) -> Result<()> {
        self.send_query(WARM_QUERY).map(drop)
    }

    /// Embeds a query, waiting at most `wait` for the embedder
    pub fn embed_query_within(&self, text: &str, wait: Duration) -> Result<QueryVector> {
        self.send_query(text)?.wait(wait)
    }

    /// Sends a query embed to the query thread and returns at once, or the cached vector
    pub fn send_query(&self, text: &str) -> Result<PendingVector> {
        let done = |vector| PendingVector {
            state: Asked::Done(vector),
            jobs: Arc::clone(&self.jobs),
        };
        if let Some(vector) = self.queries.get(text) {
            return Ok(done(QueryVector::Ready(vector)));
        }

        let Some(tx) = self.query_tx.as_ref() else {
            return Ok(done(QueryVector::Unavailable));
        };
        let (reply, rx) = mpsc::channel();
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let job = QueryJob {
            text: text.to_string(),
            reply,
        };
        if tx.send(job).is_err() {
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            bail!("writer stopped");
        }

        Ok(PendingVector {
            state: Asked::Sent(rx),
            jobs: Arc::clone(&self.jobs),
        })
    }

    pub fn get_checkpoint(&self, source: &str, external_id: &str) -> Result<Option<Checkpoint>> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .context("writer stopped")?
            .send(Command::GetCheckpoint {
                source: source.to_string(),
                external_id: external_id.to_string(),
                reply,
            })
            .context("writer stopped")?;
        rx.recv().context("writer stopped")?
    }

    pub fn set_checkpoint(
        &self,
        source: &str,
        external_id: &str,
        hash: String,
        mtime: i64,
    ) -> Result<()> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .context("writer stopped")?
            .send(Command::SetCheckpoint {
                source: source.to_string(),
                external_id: external_id.to_string(),
                hash,
                mtime,
                reply,
            })
            .context("writer stopped")?;
        rx.recv().context("writer stopped")?
    }

    /// Queues the checkpoint and returns at once, like `log_query`. A lost one only makes the
    /// collector send that session again
    pub fn queue_checkpoint(
        &self,
        source: &str,
        external_id: &str,
        hash: String,
        mtime: i64,
    ) -> Result<()> {
        let (reply, _rx) = mpsc::channel();
        self.tx
            .as_ref()
            .context("writer stopped")?
            .send(Command::SetCheckpoint {
                source: source.to_string(),
                external_id: external_id.to_string(),
                hash,
                mtime,
                reply,
            })
            .context("writer stopped")?;
        Ok(())
    }

    /// Queues the event row and returns at once, like `log_query`
    pub fn queue_event(&self, db: Db, kind: &str, payload: &str) -> Result<()> {
        let (reply, _rx) = mpsc::channel();
        self.tx
            .as_ref()
            .context("writer stopped")?
            .send(Command::LogEvent {
                db,
                kind: kind.to_string(),
                payload: payload.to_string(),
                reply,
            })
            .context("writer stopped")?;
        Ok(())
    }

    /// The kind and stored result of an idempotency key
    pub fn get_key(&self, key: &str) -> Result<Option<(String, String)>> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .context("writer stopped")?
            .send(Command::GetKey {
                key: key.to_string(),
                reply,
            })
            .context("writer stopped")?;
        rx.recv().context("writer stopped")?
    }

    pub fn put_key(&self, key: &str, kind: &str, result: &str) -> Result<()> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .context("writer stopped")?
            .send(Command::PutKey {
                key: key.to_string(),
                kind: kind.to_string(),
                result: result.to_string(),
                reply,
            })
            .context("writer stopped")?;
        rx.recv().context("writer stopped")?
    }

    pub fn apply(&self, job: Box<dyn Apply>) -> Result<Written> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .context("writer stopped")?
            .send(Command::Apply { job, reply })
            .context("writer stopped")?;
        rx.recv().context("writer stopped")?
    }

    /// Queues a job without waiting for it, for a job whose result nobody reads
    pub fn apply_nowait(&self, job: Box<dyn Apply>) -> Result<()> {
        let (reply, _rx) = mpsc::channel();
        self.tx
            .as_ref()
            .context("writer stopped")?
            .send(Command::Apply { job, reply })
            .context("writer stopped")?;
        Ok(())
    }

    /// Queues the claim scrub, which clears the old claim text in short steps between commands
    pub fn scrub(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Command::Scrub);
        }
    }

    /// Queues the merge of every full-text table into one segment, which the nightly job asks for
    pub fn optimize(&self) -> Result<()> {
        self.tx
            .as_ref()
            .context("writer stopped")?
            .send(Command::Optimize)
            .context("writer stopped")
    }

    pub fn flush_git(&self) -> Result<()> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .context("writer stopped")?
            .send(Command::FlushGit { reply })
            .context("writer stopped")?;
        rx.recv().context("writer stopped")?
    }

    /// Queues the use row and returns at once, like `log_query`
    pub fn log_use(&self, path: &str, kind: &str) -> Result<()> {
        let (reply, _rx) = mpsc::channel();
        let Some(tx) = self.tx.as_ref() else {
            return Ok(());
        };
        tx.send(Command::LogUse {
            path: path.to_string(),
            kind: kind.to_string(),
            reply,
        })
        .context("writer stopped")?;
        Ok(())
    }

    pub fn rerank(
        &self,
        query: &str,
        docs: &[String],
        budget: Duration,
    ) -> Result<Option<Vec<f32>>> {
        if docs.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let deadline = Instant::now() + budget.min(rerank::BUDGET);
        self.score(query, docs, deadline)
    }

    fn score(&self, query: &str, docs: &[String], deadline: Instant) -> Result<Option<Vec<f32>>> {
        let Some(tx) = self.rerank_tx.as_ref() else {
            return Ok(None);
        };
        self.reranked.store(true, Ordering::SeqCst);
        if self.training.load(Ordering::SeqCst) {
            return Ok(None);
        }
        // The writer may sit in a long step, so the flag can lag behind a job that took the lock
        if let Some(path) = &self.yield_lock
            && gpu::yield_lock_held(path).unwrap_or(false)
        {
            return Ok(None);
        }
        let (reply, rx) = mpsc::channel();
        tx.send(RerankJob::Score {
            query: query.to_string(),
            docs: docs.to_vec(),
            deadline,
            reply,
        })
        .context("writer stopped")?;
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("writer stopped"),
        }
    }

    /**
     * The reranker loads its model inside the first `score` call, which takes longer than the
     * query budget, so the first searches time out while the load runs on the rerank thread.
     * Scoring one pair under a budget of its own gets the load out of the way. Returns whether
     * the model answered, which is false for a writer with no reranker and in training mode
     **/
    pub fn warm_rerank(&self, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        matches!(
            self.score("warm", &["warm".to_string()], deadline),
            Ok(Some(_))
        )
    }
}

// A clone shares the channel and does not join the thread. Drop the original last
impl Clone for Writer {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            rerank_tx: self.rerank_tx.clone(),
            query_tx: self.query_tx.clone(),
            waiting: Arc::clone(&self.waiting),
            training: Arc::clone(&self.training),
            yield_lock: self.yield_lock.clone(),
            reranked: Arc::clone(&self.reranked),
            handle: None,
            rerank: None,
            query: None,
            stop: Arc::clone(&self.stop),
            closing: Arc::clone(&self.closing),
            owners: Arc::clone(&self.owners),
            config: self.config.clone(),
            jobs: Arc::clone(&self.jobs),
            queries: Arc::clone(&self.queries),
            commands: Arc::clone(&self.commands),
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        // A panic sets stop so a blocked embedder unblocks. A normal drop drains
        // the queue so ingest can finish vectors before the process exits
        if thread::panicking() {
            self.stop.store(true, Ordering::SeqCst);
        }
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        // The query thread holds a rerank sender, so it ends before the rerank thread can see its queue close
        self.query_tx.take();
        if let Some(handle) = self.query.take() {
            let _ = handle.join();
        }
        self.rerank_tx.take();
        if let Some(handle) = self.rerank.take() {
            let _ = handle.join();
        }
    }
}

/// The reranker `[search] reranker` names, which loads on the first search or the warm
pub fn configured_reranker(config: &Config, device: Device) -> ModelReranker {
    ModelReranker::new(config.search.reranker(), device, config.gpu.rerank_bytes())
}

/**
 * Creates the vault folder when it does not exist, so a fresh install starts with an empty vault.
 * The vault is brain's own. A read-only source at the vault path and every other source are left
 * alone, so a missing external root stays missing
 **/
pub fn create_vault(config: &Config) -> Result<bool> {
    let read_only = config
        .sources
        .iter()
        .any(|source| source.path == config.vault && source.read_only);
    if read_only || config.vault.exists() {
        return Ok(false);
    }

    fs::create_dir_all(&config.vault)
        .with_context(|| format!("create {}", config.vault.display()))?;
    eprintln!("created the vault folder {}", config.vault.display());
    Ok(true)
}

fn open_write(path: &Path, docs: Changed) -> Result<Connection> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let mut conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
    configure_write(&mut conn)?;
    migrate(&conn)?;
    vector::track(&mut conn, docs)?;
    vector::open(&conn)?;
    Ok(conn)
}

fn configure_write(conn: &mut Connection) -> Result<()> {
    // A deferred transaction that reads, then writes after `token add` committed beside the server, fails
    // with SQLITE_BUSY_SNAPSHOT, which the busy timeout does not retry
    conn.set_transaction_behavior(rusqlite::TransactionBehavior::Immediate);
    let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        bail!("could not enable WAL (got {mode})");
    }
    // Zero deleted bytes, since an idempotency claim or a forgotten note must not linger in free pages
    conn.execute_batch(&format!(
        "PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON; PRAGMA secure_delete = ON;
         PRAGMA journal_size_limit = {WAL_LIMIT};"
    ))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(())
}

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    let mut current: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let target = i32::try_from(MIGRATIONS.len())?;
    if current > target {
        bail!("index schema {current} is newer than this binary ({target})");
    }
    let from = current;
    while current < target {
        let sql = MIGRATIONS[usize::try_from(current)?];
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(sql)?;
        current += 1;
        tx.pragma_update(None, "user_version", current)?;
        tx.commit()?;
    }
    // A fresh index never held old claims or chunks with no offset, an older one waits for the server
    if from == 0 {
        scrub::mark(conn, CLAIMS)?;
        scrub::mark(conn, OFFSETS)?;
    }
    split::finish_small(conn)?;
    fts::secure_delete(conn)?;

    Ok(())
}

fn pick<'a>(index: &'a Connection, personal: &'a Connection, db: Db) -> &'a Connection {
    match db {
        Db::Index => index,
        Db::Personal => personal,
    }
}
