use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fmt::{Display, Formatter};
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use std::{error, fmt, io};
#[cfg(all(target_os = "linux", target_env = "gnu"))]
use std::{ptr, slice};

use anyhow::{Context as _, Result};
use rusqlite::Connection;
use serde::Serialize;

use crate::clock;
use crate::config::Config;
use crate::store::errors::Unreadable;
use crate::store::sqlite::Db;
use crate::store::vector::{self, Load, NO_VECTOR_SET, active_model};
use crate::text::calc::Rates;

/// Whether a maintenance job only writes its report, or also changes the vault
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Run {
    DryRun,
    Apply,
}

impl Run {
    /// The status of the job's `Written`
    pub fn status(self) -> &'static str {
        match self {
            Self::DryRun => "dry-run",
            Self::Apply => "applied",
        }
    }
}

/// A write that no commit has covered for this long makes the vault degraded
pub const GIT_LAG_SECS: u64 = 30 * 60;

/// An ingest found a source whose path does not exist
#[derive(Debug)]
pub struct SourceMissing {
    pub name: String,
    pub path: PathBuf,
}

impl Display for SourceMissing {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "source {} path is missing: {}",
            self.name,
            self.path.display()
        )
    }
}

impl error::Error for SourceMissing {}

#[derive(Default, Clone)]
struct Job {
    last_ok: Option<u64>,
    last_error: Option<(u64, String)>,
    failing: bool,
    running: bool,
    /// Parts of the job that run apart, such as the watcher lanes, and the error each last ended in
    failing_parts: BTreeMap<String, String>,
    fallbacks: u64,
    /// Sources the last pass found missing, as `name: path`
    missing: Vec<String>,
    /// What the last pass left unjudged and why, as `project: reason`
    unjudged: Vec<String>,
}

#[derive(Default)]
struct State {
    jobs: BTreeMap<&'static str, Job>,
    searches: SearchesView,
    recent: VecDeque<SearchTimes>,
    search_log: Option<Arc<SearchLog>>,
    dirty_since: Option<u64>,
    git_program: Option<OsString>,
    embed: Option<EmbedView>,
    /// The model the writer's embedder stores vectors under, `None` with no embedder
    model: Option<(String, i32)>,
    embedder: Load,
    /// The last counts of each file, with the commit stamp they were read at
    counts: [Option<(u64, FileCounts)>; 2],
    rerank: Option<&'static str>,
    rerank_model: Option<String>,
    /// Files the last full pass walked, per source
    walked: BTreeMap<String, u64>,
    /// Files whose frontmatter names a scope brain does not take as it is
    wrong_scopes: BTreeSet<String>,
}

/// A file with a lower share of its chunks embedded by the model in use makes health degraded
pub const VECTOR_SHARE_MIN: f64 = 0.99;
/// And only past this many chunks waiting, one commit of vectors, so a new note in a small file
/// does not turn the status
pub const WAITING_MIN: i64 = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FileCounts {
    docs: i64,
    chunks: i64,
    embedded: i64,
}

/// The chunks of one database file and how many have a vector of the model in use
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct FileVectors {
    pub chunks: i64,
    /// Chunks with a vector of the model in use
    pub embedded: i64,
    /// Chunks with none
    pub waiting: i64,
    /// `embedded / chunks`, `null` with no chunks
    pub share: Option<f64>,
    /// Whether the set a search scans is in memory
    pub store: Load,
}

impl FileVectors {
    fn behind(&self) -> bool {
        self.waiting > WAITING_MIN && self.share.is_some_and(|share| share < VECTOR_SHARE_MIN)
    }
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct VectorsView {
    pub index: FileVectors,
    pub personal: FileVectors,
}

impl VectorsView {
    fn files(&self) -> [(&'static str, &FileVectors); 2] {
        [("index", &self.index), ("personal", &self.personal)]
    }
}

/// Deletes in `DELETES_WINDOW` past this mark the index as losing rows
const DELETES_ALARM: i64 = 50;
const DELETES_WINDOW: &str = "-10 minutes";

/// The last outcome of each background job, in memory. One registry belongs to one writer
#[derive(Default)]
pub struct Jobs(Mutex<State>);

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct JobError {
    pub at: u64,
    pub message: String,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct JobView {
    pub last_ok: Option<u64>,
    pub last_error: Option<JobError>,
    /// The job made progress and has not ended. Absent when it is not running
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub running: bool,
    /// Searches that ran without this job's result because it was late. Absent when none
    #[serde(skip_serializing_if = "is_zero")]
    pub fallbacks: u64,
    /// Jobs waiting, for a job with a queue
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued: Option<u64>,
    /// Parts of the job whose last run failed, as `part: error`, while another part may succeed
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failing: Vec<String>,
    /// Sources the last pass could not find, whose docs stay. Absent when none
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
    /// Repos the last pass left unjudged, with the cause. Absent when none
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unjudged: Vec<String>,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_zero(n: &u64) -> bool {
    *n == 0
}

/**
 * Where one search spent its time. The stages add up to its wall time. `fts` runs from the start
 * until the last full-text list is done. `query_vector` is the wait for the vector past that, and
 * `vectors` the part of the vector lists, with any load of the vector store, that ran past both.
 * Vector lists that ran while full-text did count in `fts` alone. A vector that comes while the
 * search thread waits on its lists starts its vector lists at once, and `query_vector` holds them
 * too, as it ends once they are done. Inline, the search thread runs the lists itself, so its vector
 * lists never overlap them and their time is in `query_vector` or `vectors`, never in `fts`
 **/
#[derive(Default, Clone, Copy, Debug)]
pub struct SearchTimes {
    pub query_vector: Duration,
    pub fts: Duration,
    pub vectors: Duration,
    pub fusion: Duration,
    pub rerank: Duration,
    pub render: Duration,
    /// How long the vector lists ran, from their start to their end. No stage, so not in the total
    pub vector_lists: Option<Duration>,
}

impl SearchTimes {
    pub(crate) fn stages(&self) -> [(&'static str, Duration); 6] {
        [
            ("query_vector", self.query_vector),
            ("fts", self.fts),
            ("vectors", self.vectors),
            ("fusion", self.fusion),
            ("rerank", self.rerank),
            ("render", self.render),
        ]
    }

    pub fn total(&self) -> Duration {
        self.stages().iter().map(|(_, took)| *took).sum()
    }
}

impl Display for SearchTimes {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "total {} ms", self.total().as_millis())?;
        for (stage, took) in self.stages() {
            write!(f, ", {stage} {} ms", took.as_millis())?;
        }
        Ok(())
    }
}

/// How many of the latest searches `p50` and `p95` cover
pub const RECENT_SEARCHES: usize = 100;

/// Searches since the start, with the milliseconds of each stage summed
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct SearchesView {
    pub count: u64,
    pub slowest_ms: u64,
    /// The stage times of the search `slowest_ms` names
    pub slowest: BTreeMap<&'static str, u64>,
    /// Searches that took longer than `[search] slow_ms`, each with a warn line on stderr
    pub slow: u64,
    /// Lines the search log file lost because its queue was full
    pub log_dropped: u64,
    pub ms: BTreeMap<&'static str, u64>,
    /// Per stage and `total`, over the last `RECENT_SEARCHES` searches
    pub p50: BTreeMap<&'static str, u64>,
    pub p95: BTreeMap<&'static str, u64>,
    /// `p50` and `p95` of how long the vector lists ran, over the searches of the same window that
    /// ran them. No stage: the lists run beside full-text, so the stages hold little of this time
    pub vector_lists: BTreeMap<&'static str, u64>,
    /// How long the vector lists ran in the search `slowest_ms` names, `null` when it ran none
    pub slowest_vector_lists_ms: Option<u64>,
    /// Full reads of the vector store, which happen only at start and on a model change
    pub vector_loads: u64,
    /// Searches with words that ran without a vector list: no embedder, a late or failed query
    /// vector, or a failed vector scan
    pub keyword_only: u64,
}

/// What one search that ran to its end tells the registry
pub struct SearchRecord<'a> {
    pub times: &'a SearchTimes,
    /// The search gave up waiting for its query vector and ran without it
    pub embed_late: bool,
    /// A search with words that ran without a vector list
    pub keyword_only: bool,
    /// It took longer than `[search] slow_ms`
    pub slow: bool,
}

/// Where the embedder and the reranker run, as the writer last saw them
#[derive(Clone, Debug, Default)]
pub struct Devices {
    /// `cuda`, or `cpu (<reason>)`, `None` with no embedder
    pub embed: Option<String>,
    pub rerank: Option<&'static str>,
}

/// What the registry hands back to a search it recorded
pub struct Recorded {
    pub devices: Devices,
    /// The search log file, `None` when it is off
    pub log: Option<Arc<SearchLog>>,
}

/// How a run of a job, or of one part of it, ended
pub enum Outcome<'a> {
    Done,
    Failed(&'a anyhow::Error),
}

impl<'a, T> From<&'a Result<T>> for Outcome<'a> {
    fn from(result: &'a Result<T>) -> Self {
        match result {
            Ok(_) => Self::Done,
            Err(err) => Self::Failed(err),
        }
    }
}

/// What a pass found beside its outcome. A field left out keeps what the registry holds
#[derive(Default)]
pub struct Findings<'a> {
    /// The sources the pass checked, `None` for every source, and those it found missing
    pub missing: Option<(Option<&'a [String]>, &'a [SourceMissing])>,
    /// The files the pass walked in each source
    pub walked: &'a [(String, u64)],
    /// Each file the pass read, and whether its frontmatter names a wrong scope
    pub scopes: &'a [(String, bool)],
    /// What the pass left unjudged and why, empty when it judged everything
    pub unjudged: Option<&'a [String]>,
}

/// The embedder and its backlog
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct EmbedReport {
    /// `off` with no embedder. `loading` until the model is in memory
    pub state: Load,
    /// The model in use: the one the embedder stores vectors under
    pub model: Option<String>,
    /// `cuda`, or `cpu (<reason>)`
    pub device: Option<String>,
    pub vram_used_mb: Option<u64>,
    pub vram_cap_mb: Option<u64>,
    /// Over the last 64 chunks embedded, `null` while no chunk waits in the writer's queue
    pub chunks_per_sec: Option<f64>,
    /// Chunks with no vector of the model in use, over both files
    pub waiting: i64,
    /// `waiting / chunks_per_sec`, `null` when either is unknown
    pub eta_secs: Option<u64>,
}

/// Where the embedder runs, as the writer last saw it. Absent with no embedder
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct EmbedView {
    /// `cuda`, or `cpu (<reason>)`
    pub device: String,
    /// GPU memory in use on the card by every process, at the last `nvidia-smi` check
    pub vram_used_mb: Option<u64>,
    /// The most the embedder and reranker arenas may hold, `[gpu] vram_mb`
    pub vram_cap_mb: Option<u64>,
    /// Over the last 64 chunks embedded on `device`, counting only the time inside the model.
    /// `None` while the writer's queue is empty
    pub chunks_per_sec: Option<f64>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct RatesView {
    pub date: String,
    pub stale: bool,
}

#[derive(Serialize, Clone, Debug)]
pub struct HealthReport {
    pub ok: bool,
    pub status: &'static str,
    /// True until the initial ingest of the files ends
    pub indexing: bool,
    /// True while chunks wait for a vector of the model in use and the writer has an embedder
    pub embedding: bool,
    /// Docs and chunks of `index.db`
    pub docs: i64,
    pub chunks: i64,
    /// Share of the chunks of both files with a vector of the model in use, `null` with no chunks
    pub vector_share: Option<f64>,
    pub vectors: VectorsView,
    pub rates: Option<RatesView>,
    pub embed: EmbedReport,
    /// `cuda`, `cpu`, `skipped (gpu busy)`, `off (cuda failed)` or `off (load failed)`. Absent
    /// with no reranker
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rerank: Option<&'static str>,
    /// The reranker in use, as `[search] reranker` names it. Absent with no reranker
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rerank_model: Option<String>,
    pub jobs: BTreeMap<String, JobView>,
    /// Notes whose frontmatter names a scope brain does not take as it is. `brain lint` lists them
    pub wrong_scopes: usize,
    pub searches: SearchesView,
    /// `simple` when the server started with no acl file, so every valid token has full access,
    /// else `acl`
    pub access: &'static str,
    /// `optional` when the caller who asked is on a trusted network and needs no token, else
    /// `required`
    pub token: &'static str,
    /// glibc's heap counters, absent with another allocator
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heap: Option<HeapView>,
}

/// What a health report may say about a failure: the kind, and a path when there is one. The
/// error chain can hold note text or command output, so it is never copied
fn describe(err: &anyhow::Error, path: Option<&Path>) -> String {
    let mut kind = "failed".to_string();
    let mut path = path.map(Path::to_path_buf);
    for cause in err.chain() {
        if let Some(missing) = cause.downcast_ref::<SourceMissing>() {
            kind = "source missing".to_string();
            path = Some(missing.path.clone());
            break;
        }
        if let Some(unreadable) = cause.downcast_ref::<Unreadable>() {
            kind = format!("{:?}", unreadable.kind());
            path = unreadable.first_path();
            break;
        }
        if let Some(io) = cause.downcast_ref::<io::Error>() {
            kind = format!("{:?}", io.kind());
            break;
        }

        if let Some(rusqlite::Error::SqliteFailure(failure, _)) =
            cause.downcast_ref::<rusqlite::Error>()
            && failure.code == rusqlite::ErrorCode::DatabaseCorrupt
        {
            kind = format!(
                "index corrupt, run brain reindex (sqlite {})",
                failure.extended_code
            );
            break;
        }
    }
    match path {
        Some(path) => format!("{kind}: {}", path.display()),
        None => kind,
    }
}

impl State {
    fn took(&mut self, times: &SearchTimes) {
        let searches = &mut self.searches;
        searches.count += 1;
        if searches.count == 1 || millis(times.total()) > searches.slowest_ms {
            searches.slowest_ms = millis(times.total());
            searches.slowest = times
                .stages()
                .into_iter()
                .map(|(stage, took)| (stage, millis(took)))
                .collect();
            searches.slowest_vector_lists_ms = times.vector_lists.map(millis);
        }
        for (stage, took) in times.stages() {
            *searches.ms.entry(stage).or_default() += millis(took);
        }
        if self.recent.len() == RECENT_SEARCHES {
            self.recent.pop_front();
        }
        self.recent.push_back(*times);
    }

    fn devices(&self) -> Devices {
        Devices {
            embed: self.embed.as_ref().map(|view| view.device.clone()),
            rerank: self.rerank,
        }
    }
}

impl Jobs {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn ok(&self, job: &'static str) {
        let mut state = self.state();
        let entry = state.jobs.entry(job).or_default();
        entry.last_ok = Some(clock::now_secs());
        entry.failing = false;
        entry.running = false;
        entry.failing_parts.clear();
    }

    /// A job with many steps made progress, so an earlier failure no longer stands
    pub fn running(&self, job: &'static str) {
        let mut state = self.state();
        let entry = state.jobs.entry(job).or_default();
        entry.last_error = None;
        entry.failing = false;
        entry.running = true;
    }

    /// One part of `job` succeeded. It clears that part's failure and a whole run's, since each part
    /// runs again after a whole run and records its own, but never another part's
    pub fn ok_part(&self, job: &'static str, part: &str) {
        let mut state = self.state();
        let entry = state.jobs.entry(job).or_default();
        entry.last_ok = Some(clock::now_secs());
        entry.failing = false;
        entry.failing_parts.remove(part);
    }

    pub fn fail_part(&self, job: &'static str, part: &str, err: &anyhow::Error) {
        let message = describe(err, None);
        let mut state = self.state();
        let entry = state.jobs.entry(job).or_default();
        entry.last_error = Some((clock::now_secs(), message.clone()));
        entry.failing_parts.insert(part.to_string(), message);
    }

    pub fn fail(&self, job: &'static str, err: &anyhow::Error, path: Option<&Path>) {
        let message = describe(err, path);
        let mut state = self.state();
        let entry = state.jobs.entry(job).or_default();
        entry.last_error = Some((clock::now_secs(), message));
        entry.failing = true;
        entry.running = false;
    }

    /**
     * The sources the last pass of `job` found missing. A pass that checked only some sources
     * replaces only their entries, since each watcher lane passes over its own
     **/
    /// The files the last full pass walked in each source. A later pass replaces only its sources
    pub fn set_walked(&self, walked: &[(String, u64)]) {
        let mut state = self.state();
        for (source, files) in walked {
            state.walked.insert(source.clone(), *files);
        }
    }

    fn wrong_scopes(&self) -> usize {
        self.state().wrong_scopes.len()
    }

    fn set_scopes(&self, scopes: &[(String, bool)]) {
        let mut state = self.state();
        for (path, wrong) in scopes {
            if *wrong {
                state.wrong_scopes.insert(path.clone());
            } else {
                state.wrong_scopes.remove(path);
            }
        }
    }

    /// The files the last full pass walked in each source
    pub fn walked(&self) -> BTreeMap<String, u64> {
        self.state().walked.clone()
    }

    pub fn set_missing(
        &self,
        job: &'static str,
        checked: Option<&[String]>,
        missing: &[SourceMissing],
    ) {
        let mut state = self.state();
        let entry = &mut state.jobs.entry(job).or_default().missing;
        match checked {
            None => entry.clear(),
            Some(names) => entry.retain(|known| {
                !names
                    .iter()
                    .any(|name| known.starts_with(&format!("{name}: ")))
            }),
        }
        entry.extend(
            missing
                .iter()
                .map(|source| format!("{}: {}", source.name, source.path.display())),
        );
    }

    /// What the last pass of `job` left unjudged, empty when it judged everything
    pub fn set_unjudged(&self, job: &'static str, unjudged: &[String]) {
        self.state().jobs.entry(job).or_default().unjudged = unjudged.to_vec();
    }

    /// A search gave up waiting for this job and ran without it. This is not a failure
    pub fn fallback(&self, job: &'static str) {
        self.state().jobs.entry(job).or_default().fallbacks += 1;
    }

    pub fn search_took(&self, times: &SearchTimes) {
        self.state().took(times);
    }

    /// Counts a search that ran to its end, under one lock, and returns what its slow line names
    pub fn record_search(&self, search: &SearchRecord<'_>) -> Recorded {
        let mut state = self.state();
        if search.embed_late {
            state.jobs.entry("embed").or_default().fallbacks += 1;
        }
        if search.keyword_only {
            state.searches.keyword_only += 1;
        }
        state.took(search.times);
        if search.slow {
            state.searches.slow += 1;
        }
        Recorded {
            devices: state.devices(),
            log: state.search_log.clone(),
        }
    }

    pub fn devices(&self) -> Devices {
        self.state().devices()
    }

    pub fn set_search_log(&self, log: SearchLog) {
        self.state().search_log = Some(Arc::new(log));
    }

    pub fn set_embed(&self, view: EmbedView) {
        self.state().embed = Some(view);
    }

    pub fn embed(&self) -> Option<EmbedView> {
        self.state().embed.clone()
    }

    /// The writer has an embedder that stores vectors under `model`
    pub fn set_model(&self, model: &str, dim: i32) {
        self.state().model = Some((model.to_string(), dim));
    }

    pub fn model(&self) -> Option<(String, i32)> {
        self.state().model.clone()
    }

    pub fn set_embedder(&self, load: Load) {
        self.state().embedder = load;
    }

    pub fn embedder(&self) -> Load {
        self.state().embedder
    }

    /**
     * The counts of one file. A count scans an index of every chunk and every vector, about 9 ms
     * at 200,000 chunks, so it runs again only after the writer committed to the file. The stamp
     * is read before the count, so a commit between the two only costs one more count
     **/
    fn file_counts(&self, db: Db, conn: &Connection) -> Result<FileCounts> {
        let stamp = vector::stamp(conn);
        self.counts_at(db, stamp, || count_file(conn, self.model()))
    }

    fn counts_at(
        &self,
        db: Db,
        stamp: Option<u64>,
        count: impl FnOnce() -> Result<FileCounts>,
    ) -> Result<FileCounts> {
        let at = match db {
            Db::Index => 0,
            Db::Personal => 1,
        };
        let cached = self.state().counts[at];
        if let Some((seen, counts)) = cached
            && Some(seen) == stamp
        {
            return Ok(counts);
        }

        let counts = count()?;
        if let Some(stamp) = stamp {
            self.state().counts[at] = Some((stamp, counts));
        }
        Ok(counts)
    }

    pub fn set_rerank(&self, state: &'static str) {
        self.state().rerank = Some(state);
    }

    pub fn rerank(&self) -> Option<&'static str> {
        self.state().rerank
    }

    pub fn set_rerank_model(&self, model: String) {
        self.state().rerank_model = Some(model);
    }

    pub fn rerank_model(&self) -> Option<String> {
        self.state().rerank_model.clone()
    }

    pub fn searches(&self) -> SearchesView {
        let state = self.state();
        let mut p50 = BTreeMap::new();
        let mut p95 = BTreeMap::new();
        let totals: Vec<Duration> = state.recent.iter().map(SearchTimes::total).collect();
        let mut stages = vec![("total", totals)];
        for (at, (stage, _)) in SearchTimes::default().stages().into_iter().enumerate() {
            stages.push((
                stage,
                state.recent.iter().map(|t| t.stages()[at].1).collect(),
            ));
        }
        for (stage, mut took) in stages {
            if took.is_empty() {
                continue;
            }

            took.sort();
            p50.insert(stage, millis(percentile(&took, 50)));
            p95.insert(stage, millis(percentile(&took, 95)));
        }
        let mut lists: Vec<Duration> = state.recent.iter().filter_map(|t| t.vector_lists).collect();
        lists.sort();
        let mut vector_lists = BTreeMap::new();
        if !lists.is_empty() {
            vector_lists.insert("p50", millis(percentile(&lists, 50)));
            vector_lists.insert("p95", millis(percentile(&lists, 95)));
        }
        SearchesView {
            vector_lists,
            vector_loads: vector::loads(),
            log_dropped: state.search_log.as_ref().map_or(0, |log| log.dropped()),
            p50,
            p95,
            ..state.searches.clone()
        }
    }

    /// Records how a run of `job`, or of its `part`, ended
    pub fn record(&self, job: &'static str, part: Option<&str>, outcome: Outcome<'_>) {
        match (part, outcome) {
            (None, Outcome::Done) => self.ok(job),
            (None, Outcome::Failed(err)) => self.fail(job, err, None),
            (Some(part), Outcome::Done) => self.ok_part(job, part),
            (Some(part), Outcome::Failed(err)) => self.fail_part(job, part, err),
        }
    }

    /// Records what a pass of `job` found beside its outcome
    pub fn record_findings(&self, job: &'static str, findings: &Findings<'_>) {
        if let Some((checked, missing)) = findings.missing {
            self.set_missing(job, checked, missing);
        }
        self.set_walked(findings.walked);
        self.set_scopes(findings.scopes);
        if let Some(unjudged) = findings.unjudged {
            self.set_unjudged(job, unjudged);
        }
    }

    /// A vault write that no commit covers yet. The first one keeps its time
    pub fn mark_dirty(&self) {
        let mut state = self.state();
        state.dirty_since.get_or_insert_with(clock::now_secs);
    }

    pub fn mark_clean(&self) {
        self.state().dirty_since = None;
    }

    /// The program for the vault commit, `git` unless set
    pub fn git_program(&self) -> OsString {
        self.state()
            .git_program
            .clone()
            .unwrap_or_else(|| "git".into())
    }

    pub fn set_git_program(&self, program: impl Into<OsString>) {
        self.state().git_program = Some(program.into());
    }

    /// The jobs, and whether any is degraded at `now`
    pub fn snapshot(&self, now: u64) -> (BTreeMap<String, JobView>, bool) {
        let state = self.state();
        let mut degraded = state.jobs.values().any(|job| {
            job.failing
                || !job.failing_parts.is_empty()
                || !job.missing.is_empty()
                || !job.unjudged.is_empty()
        });
        if state
            .dirty_since
            .is_some_and(|since| now.saturating_sub(since) > GIT_LAG_SECS)
        {
            degraded = true;
        }
        let jobs = state
            .jobs
            .iter()
            .map(|(name, job)| {
                let view = JobView {
                    last_ok: job.last_ok,
                    last_error: job.last_error.as_ref().map(|(at, message)| JobError {
                        at: *at,
                        message: message.clone(),
                    }),
                    running: job.running,
                    fallbacks: job.fallbacks,
                    queued: None,
                    failing: job
                        .failing_parts
                        .iter()
                        .map(|(part, message)| format!("{part}: {message}"))
                        .collect(),
                    missing: job.missing.clone(),
                    unjudged: job.unjudged.clone(),
                };
                (name.to_string(), view)
            })
            .collect();
        (jobs, degraded)
    }
}

/// The nearest-rank percentile of sorted, non-empty times
fn percentile(sorted: &[Duration], p: usize) -> Duration {
    let rank = (sorted.len() * p).div_ceil(100).max(1);
    sorted[rank - 1]
}

fn millis(took: Duration) -> u64 {
    u64::try_from(took.as_millis()).unwrap_or(u64::MAX)
}

/// Counts through the `vectors_model` index, a chunk has at most one vector per model
pub(crate) const VECTOR_COUNT: &str = "SELECT count(*) FROM vectors WHERE model = ?1 AND dim = ?2";

/// Docs, chunks and the share of chunks with a vector from the active model
/**
 * Signs that the index is losing rows: many deletes in the last minutes, or a source holding fewer
 * rows than the files its last full pass walked. Both databases count, since personal sources live
 * in their own file
 **/
fn row_loss(jobs: &Jobs, conns: &[&Connection]) -> Result<Vec<String>> {
    let mut losing = Vec::new();
    let mut deletes = 0;
    for conn in conns {
        deletes += conn.query_row(
            "SELECT count(*) FROM events WHERE kind = 'delete' AND ts >= datetime('now', ?1)",
            [DELETES_WINDOW],
            |row| row.get::<_, i64>(0),
        )?;
    }
    if deletes > DELETES_ALARM {
        losing.push(format!("{deletes} docs deleted in the last 10 minutes"));
    }

    let walked = jobs.walked();
    for (source, files) in walked {
        let (low, high) = (format!("{source}/"), format!("{source}0"));
        let mut held: u64 = 0;
        for conn in conns {
            let rows: i64 = conn.query_row(
                "SELECT count(*) FROM docs WHERE path >= ?1 AND path < ?2",
                [&low, &high],
                |row| row.get(0),
            )?;
            held += u64::try_from(rows).unwrap_or(0);
        }
        if held + (files / 100).max(5) < files {
            losing.push(format!("{source} holds {held} rows for {files} files"));
        }
    }
    Ok(losing)
}

/// Counts the file's vectors of `model`. With no embedder that is the set the file has active,
/// the one a search reads
fn count_file(conn: &Connection, model: Option<(String, i32)>) -> Result<FileCounts> {
    let docs: i64 = conn.query_row("SELECT count(*) FROM docs", [], |row| row.get(0))?;
    let chunks: i64 = conn.query_row("SELECT count(*) FROM chunks", [], |row| row.get(0))?;
    let model = match model {
        Some(model) => Some(model),
        None => active_model(conn)?,
    };
    let embedded: i64 = match model {
        Some((model, dim)) => {
            conn.query_row(VECTOR_COUNT, rusqlite::params![model, dim], |row| {
                row.get(0)
            })?
        }
        None => 0,
    };
    Ok(FileCounts {
        docs,
        chunks,
        // A vector row goes with its chunk, so more vectors than chunks means a foreign key was off
        embedded: embedded.min(chunks),
    })
}

/// The docs and chunks of a file, and the share of its chunks in the set a search reads
pub fn index_counts(conn: &Connection) -> Result<(i64, i64, Option<f64>)> {
    let counts = count_file(conn, None)?;
    Ok((
        counts.docs,
        counts.chunks,
        share(counts.embedded, counts.chunks),
    ))
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "a share needs no more than f64 precision"
)]
fn share(embedded: i64, chunks: i64) -> Option<f64> {
    (chunks > 0).then(|| embedded as f64 / chunks as f64)
}

fn file_vectors(counts: FileCounts, store: Load) -> FileVectors {
    FileVectors {
        chunks: counts.chunks,
        embedded: counts.embedded,
        waiting: counts.chunks - counts.embedded,
        share: share(counts.embedded, counts.chunks),
        store,
    }
}

/// Whole seconds until `waiting` chunks are embedded at `rate` chunks a second
#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "an estimate in whole seconds, from a positive rate and a positive count"
)]
fn eta_secs(waiting: i64, rate: Option<f64>) -> Option<u64> {
    let rate = rate.filter(|rate| *rate > 0.0)?;
    (waiting > 0).then(|| (waiting as f64 / rate).ceil() as u64)
}

/// The rates file in the data dir. `None` when there is no file, which is a host without rates.
/// An unreadable or invalid file is an error
pub fn rates_status(data_dir: &Path, now: u64) -> Option<Result<RatesView, anyhow::Error>> {
    let path = data_dir.join("rates.json");
    if !path.exists() {
        return None;
    }
    Some(
        Rates::load(&path)
            .map(|rates| RatesView {
                stale: rates.is_stale(now),
                date: rates.date,
            })
            .map_err(|err| {
                // Keep the io kind when there is one, drop the parse text
                match err.downcast::<io::Error>() {
                    Ok(io) => anyhow::Error::new(io),
                    Err(_) => anyhow::anyhow!("invalid"),
                }
            }),
    )
}

/// Builds the report from the registry, the index and the rates file
pub fn report(
    jobs: &Jobs,
    conn: &Connection,
    personal: &Connection,
    data_dir: &Path,
    indexing: &AtomicBool,
) -> Result<HealthReport> {
    let now = clock::now_secs();
    let counts = jobs.file_counts(Db::Index, conn)?;
    let personal_counts = jobs.file_counts(Db::Personal, personal)?;
    let vectors = VectorsView {
        index: file_vectors(counts, vector::store(conn)),
        personal: file_vectors(personal_counts, vector::store(personal)),
    };
    let waiting = vectors.index.waiting + vectors.personal.waiting;
    let embedder = jobs.embedder();
    let shown = jobs.embed();
    let rate = shown.as_ref().and_then(|embed| embed.chunks_per_sec);
    let embed = EmbedReport {
        state: embedder,
        model: jobs.model().map(|(model, _)| model),
        device: shown.as_ref().map(|embed| embed.device.clone()),
        vram_used_mb: shown.as_ref().and_then(|embed| embed.vram_used_mb),
        vram_cap_mb: shown.as_ref().and_then(|embed| embed.vram_cap_mb),
        chunks_per_sec: rate,
        waiting,
        eta_secs: eta_secs(waiting, rate),
    };
    let (mut views, mut degraded) = jobs.snapshot(now);
    // With no embedder nothing fills the vectors, and keyword search is all this brain serves
    let behind: Vec<String> = vectors
        .files()
        .into_iter()
        .filter(|(_, file)| embedder != Load::Off && file.behind())
        .map(|(name, file)| {
            format!(
                "{name}: {} of {} chunks wait for a vector",
                file.waiting, file.chunks
            )
        })
        .collect();
    if !behind.is_empty() {
        degraded = true;
        views.insert(
            "vectors".into(),
            JobView {
                last_ok: None,
                last_error: Some(JobError {
                    at: now,
                    message: NO_VECTOR_SET.to_string(),
                }),
                running: embedder != Load::Off,
                fallbacks: 0,
                queued: u64::try_from(waiting).ok(),
                failing: behind,
                missing: Vec::new(),
                unjudged: Vec::new(),
            },
        );
    }
    let losing = row_loss(jobs, &[conn, personal])?;
    if !losing.is_empty() {
        degraded = true;
        views.insert(
            "index".into(),
            JobView {
                last_ok: None,
                last_error: Some(JobError {
                    at: now,
                    message: losing.join("; "),
                }),
                running: false,
                fallbacks: 0,
                queued: None,
                failing: losing,
                missing: Vec::new(),
                unjudged: Vec::new(),
            },
        );
    }
    let mut rates = None;
    match rates_status(data_dir, now) {
        None => {}
        Some(Ok(view)) => {
            views.insert(
                "rates".into(),
                JobView {
                    last_ok: Some(now),
                    last_error: None,
                    running: false,
                    fallbacks: 0,
                    queued: None,
                    failing: Vec::new(),
                    missing: Vec::new(),
                    unjudged: Vec::new(),
                },
            );
            rates = Some(view);
        }
        Some(Err(err)) => {
            degraded = true;
            let path = data_dir.join("rates.json");
            views.insert(
                "rates".into(),
                JobView {
                    last_ok: None,
                    last_error: Some(JobError {
                        at: now,
                        message: match err.downcast_ref::<io::Error>() {
                            Some(io) => format!("{:?}: {}", io.kind(), path.display()),
                            None => format!("invalid: {}", path.display()),
                        },
                    }),
                    running: false,
                    fallbacks: 0,
                    queued: None,
                    failing: Vec::new(),
                    missing: Vec::new(),
                    unjudged: Vec::new(),
                },
            );
        }
    }
    Ok(HealthReport {
        ok: true,
        status: if degraded { "degraded" } else { "ok" },
        indexing: indexing.load(Ordering::SeqCst),
        embedding: waiting > 0 && embedder != Load::Off,
        docs: counts.docs,
        chunks: counts.chunks,
        vector_share: share(
            counts.embedded + personal_counts.embedded,
            counts.chunks + personal_counts.chunks,
        ),
        vectors,
        rates,
        embed,
        rerank: jobs.rerank(),
        rerank_model: jobs.rerank_model(),
        jobs: views,
        wrong_scopes: jobs.wrong_scopes(),
        searches: jobs.searches(),
        access: "acl",
        token: "required",
        heap: heap_stats(),
    })
}

/// Lines that wait for the writer thread. A trace line is about 15 kB, so this holds a few MB
const QUEUE: usize = 256;

/// The search log file, one JSON object per line, off unless `[search] log` or `BRAIN_SEARCH_LOG`
/// names a path. A search hands its line to a thread through a bounded queue and never waits
pub struct SearchLog {
    tx: Option<SyncSender<String>>,
    thread: Option<JoinHandle<()>>,
    dropped: AtomicU64,
}

/// `BRAIN_SEARCH_LOG` when set, else `[search] log`, and no path when both are empty. A relative
/// path is under the data folder
pub fn search_log_path(config: &Config, env: Option<OsString>) -> Option<PathBuf> {
    let path = env
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| config.search.log.clone())
        .filter(|path| !path.as_os_str().is_empty())?;
    Some(config.data_dir.join(path))
}

impl SearchLog {
    /// Appends to `path`, and renames it to `<path>.1` once it passes `max_bytes`
    pub fn open(path: PathBuf, max_bytes: u64) -> Result<Self> {
        let file = append(&path)?;
        let size = file.metadata().map_or(0, |meta| meta.len());
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let thread = thread::Builder::new()
            .name("brain-search-log".into())
            .spawn(move || write_lines(&rx, &path, file, size, max_bytes))
            .context("spawn the search log thread")?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
            dropped: AtomicU64::new(0),
        })
    }

    /// Queues one line. A full queue drops it and counts the drop
    pub fn send(&self, line: String) {
        let sent = self.tx.as_ref().is_some_and(|tx| tx.try_send(line).is_ok());
        if !sent {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Lines dropped since the start because the queue was full
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl Drop for SearchLog {
    fn drop(&mut self) {
        // The thread ends when the channel closes, with every queued line written
        self.tx = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn append(path: &Path) -> Result<File> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))
}

fn rotated(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".1");
    PathBuf::from(name)
}

fn write_lines(rx: &Receiver<String>, path: &Path, mut file: File, mut size: u64, max: u64) {
    let mut failed = false;
    for line in rx {
        let bytes = u64::try_from(line.len())
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        if size > 0 && size.saturating_add(bytes) > max {
            // One old file stays, so the log holds at most twice the limit
            let fresh = fs::rename(path, rotated(path))
                .map_err(anyhow::Error::from)
                .and_then(|()| append(path));
            match fresh {
                Ok(fresh) => {
                    file = fresh;
                    size = 0;
                }
                Err(err) => eprintln!("search log: rotate {}: {err:#}", path.display()),
            }
        }
        match writeln!(file, "{line}") {
            Ok(()) => {
                size = size.saturating_add(bytes);
                failed = false;
            }
            // One line per run of failures, so a full disk does not flood stderr
            Err(err) if !failed => {
                eprintln!("search log: write {}: {err}", path.display());
                failed = true;
            }
            Err(_) => {}
        }
    }
}

/// glibc's heap counters for `/health`, to tell live heap from the free holes the arenas keep
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct HeapView {
    /// Bytes in live allocations under the mmap threshold, across all arenas
    pub in_use: u64,
    /// Bytes freed but kept by the arenas
    pub free: u64,
    /// The free top of the main arena, which a trim gives back first
    pub top: u64,
    /// Bytes in allocations over the mmap threshold, each in its own mapping
    pub mmapped: u64,
    /// One entry per arena, the main arena (`[heap]`) first
    pub arenas: Vec<ArenaView>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct ArenaView {
    pub size: u64,
    pub in_use: u64,
    pub free: u64,
}

/// `None` where the allocator is not glibc's
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn heap_stats() -> Option<HeapView> {
    // SAFETY: mallinfo2 takes no pointer and returns a plain struct
    let info = unsafe { libc::mallinfo2() };
    let bytes = |value: usize| u64::try_from(value).unwrap_or(u64::MAX);
    Some(HeapView {
        in_use: bytes(info.uordblks),
        free: bytes(info.fordblks),
        top: bytes(info.keepcost),
        mmapped: bytes(info.hblkhd),
        arenas: malloc_info().map(|xml| arenas(&xml)).unwrap_or_default(),
    })
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn heap_stats() -> Option<HeapView> {
    None
}

/// The XML report of `malloc_info`, the one glibc call that breaks the counters down per arena
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn malloc_info() -> Option<String> {
    let mut buf: *mut libc::c_char = ptr::null_mut();
    let mut len: libc::size_t = 0;
    // SAFETY: buf and len outlive the stream, which fclose closes below
    let stream = unsafe { libc::open_memstream(&raw mut buf, &raw mut len) };
    if stream.is_null() {
        return None;
    }

    // SAFETY: stream is an open FILE that nothing else uses
    let written = unsafe { libc::malloc_info(0, stream) };
    // SAFETY: stream is open and closed once, which sets buf and len
    let closed = unsafe { libc::fclose(stream) };
    if buf.is_null() {
        return None;
    }

    let text = (written == 0 && closed == 0).then(|| {
        // SAFETY: after fclose buf holds len bytes that open_memstream wrote
        let bytes = unsafe { slice::from_raw_parts(buf.cast::<u8>(), len) };
        String::from_utf8_lossy(bytes).into_owned()
    });
    // SAFETY: open_memstream allocated buf with malloc, and nothing reads it after this
    unsafe { libc::free(buf.cast()) };
    text
}

/// Free is the fast and the rest bins together, which include the arena's top chunk
#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
fn arenas(xml: &str) -> Vec<ArenaView> {
    xml.split("<heap nr=")
        .skip(1)
        .map(|heap| {
            let heap = heap.split("</heap>").next().unwrap_or(heap);
            let size = size_of(heap, "<system type=\"current\"");
            let free =
                size_of(heap, "<total type=\"fast\"") + size_of(heap, "<total type=\"rest\"");
            ArenaView {
                size,
                in_use: size.saturating_sub(free),
                free,
            }
        })
        .collect()
}

/// The `size` attribute of the first element that starts with `tag`, 0 when it is missing
#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
fn size_of(heap: &str, tag: &str) -> u64 {
    let Some(start) = heap.find(tag) else {
        return 0;
    };
    let element = &heap[start..];
    let element = element.split("/>").next().unwrap_or(element);
    element
        .split_once(" size=\"")
        .and_then(|(_, rest)| rest.split('"').next())
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::io::ErrorKind;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::clock;
    use crate::read::bench::config_at;
    use crate::store::db::migrate;
    use crate::testing::NO_WAIT;

    /// A database file with one doc of `chunks` chunks, and for each model a vector on its first chunks
    fn filled(path: &Path, chunks: i64, vectors: &[(&str, i64)]) -> Connection {
        let conn = Connection::open(path).unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO docs (id, path, hash, type, scope) VALUES (1, 'a.md', 'h', 'note', 'global')",
            [],
        )
        .unwrap();
        conn.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
             INSERT INTO chunks (id, doc_id, ordinal, text) SELECT i, 1, i, 'text ' || i FROM n",
            [chunks],
        )
        .unwrap();
        for (model, count) in vectors {
            embed_up_to(&conn, model, *count);
        }
        conn
    }

    fn embed_up_to(conn: &Connection, model: &str, count: i64) {
        conn.execute(
            "INSERT OR IGNORE INTO vectors (chunk_id, model, dim, vec)
             SELECT id, ?1, 16, zeroblob(16) FROM chunks WHERE id <= ?2",
            rusqlite::params![model, count],
        )
        .unwrap();
    }

    fn health(jobs: &Jobs, index: &Connection, personal: &Connection) -> serde_json::Value {
        let dir = tempfile::tempdir().unwrap();
        let report = report(jobs, index, personal, dir.path(), &AtomicBool::new(false)).unwrap();
        serde_json::to_value(report).unwrap()
    }

    fn embedding_jobs(model: &str) -> Jobs {
        let jobs = Jobs::default();
        jobs.set_model(model, 16);
        jobs.set_embedder(Load::Ready);
        jobs
    }

    #[test]
    fn vectors_of_an_older_model_count_as_none_and_every_chunk_waits_in_each_file() {
        let dir = tempfile::tempdir().unwrap();
        let index = filled(&dir.path().join("index.db"), 200, &[("old", 200)]);
        let personal = filled(&dir.path().join("personal.db"), 100, &[("old", 100)]);
        let health = health(&embedding_jobs("new"), &index, &personal);
        assert_eq!(health["vector_share"], 0.0, "{health}");
        assert_eq!(
            health["vectors"]["index"],
            serde_json::json!({ "chunks": 200, "embedded": 0, "waiting": 200, "share": 0.0, "store": "off" }),
        );
        assert_eq!(
            health["vectors"]["personal"],
            serde_json::json!({ "chunks": 100, "embedded": 0, "waiting": 100, "share": 0.0, "store": "off" }),
        );
        assert_eq!(health["embed"]["waiting"], 300, "{health}");
        assert_eq!(health["embed"]["model"], "new", "{health}");
        assert_eq!(health["embedding"], true, "{health}");
        assert_eq!(health["ok"], true, "{health}");
        assert_eq!(health["status"], "degraded", "{health}");
        let job = &health["jobs"]["vectors"];
        assert_eq!(job["last_error"]["message"], NO_VECTOR_SET, "{health}");
        assert_eq!(
            job["failing"],
            serde_json::json!([
                "index: 200 of 200 chunks wait for a vector",
                "personal: 100 of 100 chunks wait for a vector"
            ]),
        );
    }

    #[test]
    fn a_half_embedded_personal_file_shows_its_own_share_while_the_total_stays_high() {
        let dir = tempfile::tempdir().unwrap();
        let index = filled(&dir.path().join("index.db"), 20_000, &[("new", 20_000)]);
        let personal = filled(
            &dir.path().join("personal.db"),
            200,
            &[("old", 200), ("new", 100)],
        );
        let jobs = embedding_jobs("new");
        let before = health(&jobs, &index, &personal);
        assert!(
            before["vector_share"].as_f64().unwrap() > VECTOR_SHARE_MIN,
            "{before}"
        );
        assert_eq!(before["vectors"]["index"]["share"], 1.0, "{before}");
        assert_eq!(before["vectors"]["index"]["waiting"], 0, "{before}");
        assert_eq!(before["vectors"]["personal"]["share"], 0.5, "{before}");
        assert_eq!(before["vectors"]["personal"]["waiting"], 100, "{before}");
        assert_eq!(before["status"], "degraded", "{before}");
        assert_eq!(
            before["jobs"]["vectors"]["failing"],
            serde_json::json!(["personal: 100 of 200 chunks wait for a vector"]),
        );

        // One commit of vectors still waiting is a new note, and does not turn the status
        embed_up_to(&personal, "new", 200 - WAITING_MIN);
        let few = health(&jobs, &index, &personal);
        assert_eq!(few["vectors"]["personal"]["waiting"], WAITING_MIN, "{few}");
        assert_eq!(few["embedding"], true, "{few}");
        assert_eq!(few["status"], "ok", "{few}");

        embed_up_to(&personal, "new", 200);
        let after = health(&jobs, &index, &personal);
        assert_eq!(after["vector_share"], 1.0, "{after}");
        assert_eq!(after["embed"]["waiting"], 0, "{after}");
        assert_eq!(after["embedding"], false, "{after}");
        assert_eq!(after["status"], "ok", "{after}");
        assert!(after["jobs"]["vectors"].is_null(), "{after}");
    }

    /// Search works with no embedder, so a brain that has none is up and not degraded
    #[test]
    fn a_brain_with_no_embedder_is_ok_with_no_vectors() {
        let dir = tempfile::tempdir().unwrap();
        let index = filled(&dir.path().join("index.db"), 200, &[]);
        let personal = filled(&dir.path().join("personal.db"), 100, &[]);
        let health = health(&Jobs::default(), &index, &personal);
        assert_eq!(health["status"], "ok", "{health}");
        assert_eq!(health["embedding"], false, "{health}");
        assert_eq!(health["embed"]["state"], "off", "{health}");
        assert_eq!(health["embed"]["waiting"], 300, "{health}");
        assert_eq!(health["vector_share"], 0.0, "{health}");
    }

    #[test]
    fn the_time_left_needs_a_rate_and_a_backlog() {
        assert_eq!(eta_secs(141, Some(14.0)), Some(11));
        assert_eq!(eta_secs(141, None), None);
        assert_eq!(eta_secs(141, Some(0.0)), None);
        assert_eq!(eta_secs(0, Some(14.0)), None);
    }

    /// A count scans every chunk and vector, so health counts again only after the writer commits
    #[test]
    fn the_counts_are_read_again_only_after_the_stamp_of_the_file_moves() {
        let jobs = Jobs::default();
        let mut reads = 0;
        let mut read = |stamp| {
            jobs.counts_at(Db::Index, stamp, || {
                reads += 1;
                Ok(FileCounts {
                    chunks: reads,
                    ..FileCounts::default()
                })
            })
            .unwrap()
            .chunks
        };
        assert_eq!([read(Some(7)), read(Some(7)), read(Some(7))], [1, 1, 1]);
        assert_eq!([read(Some(8)), read(Some(8))], [2, 2]);
        // With no writer in the process another one may commit unseen, so every call counts
        assert_eq!([read(None), read(None)], [3, 4]);
        // The other file keeps its own
        let personal = jobs
            .counts_at(Db::Personal, Some(8), || Ok(FileCounts::default()))
            .unwrap();
        assert_eq!(personal.chunks, 0);
    }

    #[test]
    fn percentiles_cover_only_the_last_hundred_searches() {
        let jobs = Jobs::default();
        let slow = SearchTimes {
            fts: Duration::from_secs(9),
            ..SearchTimes::default()
        };
        jobs.search_took(&slow);
        assert!(jobs.searches().vector_lists.is_empty());
        for ms in 1..=100 {
            jobs.search_took(&SearchTimes {
                fts: Duration::from_millis(ms),
                render: Duration::from_millis(1),
                // Every other search ran its vector lists, for twice its full-text time
                vector_lists: (ms % 2 == 0).then(|| Duration::from_millis(ms * 2)),
                ..SearchTimes::default()
            });
        }
        let view = jobs.searches();
        // The vector lists are no stage, so the totals below do not hold them
        assert_eq!(view.vector_lists["p50"], 100);
        assert_eq!(view.vector_lists["p95"], 192);
        assert_eq!(view.slowest_vector_lists_ms, None);
        assert!(!view.p50.contains_key("vector_lists"), "{view:?}");
        assert_eq!(view.count, 101);
        assert_eq!(view.slowest_ms, 9000);
        assert_eq!(view.p50["fts"], 50);
        assert_eq!(view.p95["fts"], 95);
        assert_eq!(view.p95["total"], 96);
        assert_eq!(view.p95["render"], 1);
    }

    #[test]
    fn a_failed_job_degrades_until_it_succeeds() {
        let jobs = Jobs::default();
        jobs.ok("ingest");
        assert!(!jobs.snapshot(clock::now_secs()).1);
        let err = anyhow::Error::new(SourceMissing {
            name: "docs".into(),
            path: "/nope".into(),
        })
        .context("secret note text");
        jobs.fail("ingest", &err, None);
        let (views, degraded) = jobs.snapshot(clock::now_secs());
        assert!(degraded);
        let message = &views["ingest"].last_error.as_ref().unwrap().message;
        assert_eq!(message, "source missing: /nope");
        jobs.ok("ingest");
        let (views, degraded) = jobs.snapshot(clock::now_secs());
        assert!(!degraded);
        assert!(views["ingest"].last_error.is_some());
    }

    #[test]
    fn a_lane_pass_replaces_only_the_missing_entries_of_its_sources() {
        let jobs = Jobs::default();
        let missing = |name: &str| SourceMissing {
            name: name.into(),
            path: format!("/mnt/{name}").into(),
        };
        jobs.set_missing("ingest", None, &[missing("docs"), missing("blog")]);
        jobs.set_missing("ingest", Some(&["vault".to_string()]), &[]);
        jobs.set_missing("ingest", Some(&["blog".to_string()]), &[]);
        let (views, _) = jobs.snapshot(clock::now_secs());
        assert_eq!(views["ingest"].missing, vec!["docs: /mnt/docs".to_string()]);
    }

    #[test]
    fn an_old_uncommitted_write_degrades() {
        let jobs = Jobs::default();
        jobs.mark_dirty();
        let now = clock::now_secs();
        assert!(!jobs.snapshot(now + GIT_LAG_SECS - 5).1);
        assert!(jobs.snapshot(now + GIT_LAG_SECS + 5).1);
        jobs.mark_clean();
        assert!(!jobs.snapshot(now + GIT_LAG_SECS + 5).1);
    }

    #[test]
    fn io_errors_report_the_kind_and_the_path_only() {
        let io = io::Error::from(ErrorKind::NotFound);
        let err = anyhow::Error::new(io).context("run git: body text");
        assert_eq!(
            describe(&err, Some(Path::new("/vault"))),
            "NotFound: /vault"
        );
    }

    fn index_with(deletes: usize, rows: &[&str]) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE events (id INTEGER PRIMARY KEY, ts TEXT NOT NULL, kind TEXT NOT NULL, payload TEXT NOT NULL);
             CREATE TABLE docs (id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE);",
        )
        .unwrap();
        for _ in 0..deletes {
            conn.execute(
                "INSERT INTO events (ts, kind, payload) VALUES (datetime('now'), 'delete', '{}')",
                [],
            )
            .unwrap();
        }
        for path in rows {
            conn.execute("INSERT INTO docs (path) VALUES (?1)", [path])
                .unwrap();
        }
        conn
    }

    #[test]
    fn many_deletes_in_ten_minutes_mark_the_index_losing_rows() {
        let jobs = Jobs::default();
        let index = index_with(30, &[]);
        let personal = index_with(21, &[]);
        let losing = row_loss(&jobs, &[&index, &personal]).unwrap();
        assert_eq!(losing, ["51 docs deleted in the last 10 minutes"]);

        let calm = index_with(50, &[]);
        let none = index_with(0, &[]);
        assert_eq!(
            row_loss(&jobs, &[&calm, &none]).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_source_short_of_its_walked_files_is_reported_across_both_databases() {
        let jobs = Jobs::default();
        jobs.set_walked(&[("sessions".to_string(), 100), ("notes".to_string(), 10)]);
        let sessions: Vec<String> = (0..60).map(|n| format!("sessions/a/{n}.md")).collect();
        let notes: Vec<String> = (0..10).map(|n| format!("notes/{n}.md")).collect();
        let index = index_with(0, &sessions.iter().map(String::as_str).collect::<Vec<_>>());
        let personal = index_with(0, &notes.iter().map(String::as_str).collect::<Vec<_>>());
        let losing = row_loss(&jobs, &[&index, &personal]).unwrap();
        assert_eq!(losing, ["sessions holds 60 rows for 100 files"]);

        // Within 1% or 5 rows, a source still in the middle of a pass is not flagged
        let near: Vec<String> = (0..96).map(|n| format!("sessions/a/{n}.md")).collect();
        let index = index_with(0, &near.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(
            row_loss(&jobs, &[&index, &personal]).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn the_log_is_off_unless_the_config_or_the_env_names_a_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_at(dir.path());
        assert_eq!(search_log_path(&config, None), None, "off by default");
        assert_eq!(search_log_path(&config, Some(OsString::new())), None);
        config.search.log = Some(PathBuf::from("search.log"));
        assert_eq!(
            search_log_path(&config, None),
            Some(config.data_dir.join("search.log")),
            "a relative path is under the data folder"
        );
        assert_eq!(
            search_log_path(&config, Some("/tmp/run.log".into())),
            Some(PathBuf::from("/tmp/run.log")),
            "the env wins for one run"
        );
    }

    #[test]
    fn lines_land_in_order_and_the_file_rotates_past_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs").join("search.log");
        let log = SearchLog::open(path.clone(), 64).unwrap();
        let line = |n: usize| format!("{{\"n\":{n},\"pad\":\"{}\"}}", "x".repeat(10));
        for n in 0..4 {
            log.send(line(n));
        }
        assert_eq!(log.dropped(), 0);
        // Dropping the log writes what is queued and ends its thread
        drop(log);
        let old = fs::read_to_string(rotated(&path)).unwrap();
        let new = fs::read_to_string(&path).unwrap();
        assert_eq!(
            old,
            format!("{}\n{}\n", line(0), line(1)),
            "two lines fit 64 bytes"
        );
        assert_eq!(new, format!("{}\n{}\n", line(2), line(3)));
    }

    #[test]
    fn a_full_queue_drops_the_line_and_never_holds_the_sender() {
        let (tx, rx) = mpsc::sync_channel(1);
        // Nothing reads `rx`, as with a writer thread stuck on a disk that does not answer
        let log = SearchLog {
            tx: Some(tx),
            thread: None,
            dropped: AtomicU64::new(0),
        };
        let started = Instant::now();
        for _ in 0..3 {
            log.send("line".to_string());
        }
        assert!(
            started.elapsed() < NO_WAIT,
            "a send waited {:?} for the queue",
            started.elapsed()
        );
        assert_eq!(log.dropped(), 2, "one line fits the queue of one");
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1)).as_deref(),
            Ok("line")
        );
    }

    /// glibc 2.41's `malloc_info` for a main arena and one thread arena
    const REPORT: &str = r#"<malloc version="1">
<heap nr="0">
<sizes>
  <size from="17" to="32" total="64" count="2"/>
  <unsorted from="1041" to="1041" total="1041" count="1"/>
</sizes>
<total type="fast" count="2" size="64"/>
<total type="rest" count="40" size="300000"/>
<system type="current" size="1000000"/>
<system type="max" size="1200000"/>
<aspace type="total" size="1000000"/>
<aspace type="mprotect" size="1000000"/>
</heap>
<heap nr="1">
<sizes>
</sizes>
<total type="fast" count="0" size="0"/>
<total type="rest" count="1" size="5000"/>
<system type="current" size="135168"/>
<system type="max" size="135168"/>
<aspace type="total" size="135168"/>
<aspace type="mprotect" size="135168"/>
<aspace type="subheaps" size="1"/>
</heap>
<total type="fast" count="2" size="64"/>
<total type="rest" count="41" size="305000"/>
<total type="mmap" count="2" size="450000000"/>
<system type="current" size="1135168"/>
<system type="max" size="1335168"/>
<aspace type="total" size="1135168"/>
<aspace type="mprotect" size="1135168"/>
</malloc>
"#;

    #[test]
    fn each_arena_reports_its_size_and_what_is_free_in_it() {
        assert_eq!(
            arenas(REPORT),
            vec![
                ArenaView {
                    size: 1_000_000,
                    in_use: 699_936,
                    free: 300_064,
                },
                ArenaView {
                    size: 135_168,
                    in_use: 130_168,
                    free: 5000,
                },
            ],
            "the totals after the last heap belong to no arena"
        );
    }

    #[test]
    fn a_report_with_no_heaps_has_no_arenas() {
        assert!(
            arenas("<malloc version=\"1\">\n</malloc>\n").is_empty(),
            "no heap element, no arena"
        );
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn glibc_reports_the_main_arena_and_live_bytes() {
        let held = vec![7u8; 1 << 20];
        let view = heap_stats().expect("glibc has heap counters");
        assert!(!view.arenas.is_empty(), "the main arena is always there");
        assert!(view.in_use + view.mmapped >= 1 << 20, "{view:?}");
        drop(held);
    }
}
