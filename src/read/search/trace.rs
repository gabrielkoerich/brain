//! What one search did and why it ranked what it ranked: for `BRAIN_DEBUG=2`, `brain search --trace`,
//! the evals and the slow-search warning. A search that nobody traces keeps one row count per list

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fmt::Write as _;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{Hit, RRF_K};
use crate::clock;
use crate::store::filters::{Ask, Asker, Filters};
use crate::store::jobs::{Devices, SearchTimes};
use crate::store::sqlite::Db;

/// Rows of each list and of each order a trace keeps unless the caller asks for more
pub const TOP: usize = 10;
/// Lists whose row count a search keeps with no trace. One past this is traced and not counted
const COUNTED: usize = 16;
/// Characters of the query the slow-search line on stderr shows
const QUERY_SHOWN: usize = 80;

/// A chunk of a doc in one database
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct At {
    pub db: Db,
    pub doc: i64,
    pub chunk: i64,
}

/// A row of a list or of the pool, as the trace sees it
pub trait Row {
    fn at(&self) -> At;

    fn score(&self) -> f64 {
        0.0
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Order {
    LowerBetter,
    HigherBetter,
}

#[derive(Clone, Copy, Debug)]
pub enum Stage {
    /// Reciprocal rank fusion, before the reranker and the boosts
    Fused,
    /// After the reranker's blend and the boosts
    Boosted,
}

/// What `Record::vectors` holds when the vector lists were searched
pub const RAN: &str = "ran";
/// The embedder was busy past the wait
pub const VECTOR_LATE: &str = "query vector late";
pub const NO_QUERY_VECTOR: &str = "the embedder gave no query vector";
pub const NOT_ASKED: &str = "no query vector asked";
pub const SCAN_FAILED: &str = "the vector scan failed";

/// 0 with `BRAIN_DEBUG` unset, 2 for `2` or `trace`, 1 for any other value. Read once
pub fn debug_level() -> u8 {
    static LEVEL: OnceLock<u8> = OnceLock::new();
    *LEVEL.get_or_init(|| level_of(env::var("BRAIN_DEBUG").ok().as_deref()))
}

fn level_of(value: Option<&str>) -> u8 {
    match value {
        None => 0,
        Some("2" | "trace") => 2,
        Some(_) => 1,
    }
}

/// How the query was read
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Reading {
    /// False for a query with operators
    pub plain: bool,
    /// The full-text expression of the first pass, whose words a chunk must all hold
    pub required: String,
    /// The OR of the uncommon words, tried when the first pass finds too few
    pub loose: String,
    /// What the session list kept of `loose`, rarest first. Empty when it kept all or never ran
    pub rarest: String,
    pub identifiers: String,
    pub trigram: String,
    /// The first and last day of the period the query names
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period: Option<(i64, i64)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListRow {
    pub rank: usize,
    pub path: String,
    pub chunk: i64,
    pub score: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct List {
    pub name: String,
    pub weight: f64,
    pub rows: usize,
    /// Why the list has no rows. Absent when it has some
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    pub top: Vec<ListRow>,
}

/// A doc's place in one list. `add` is what the list gave the doc's score, 0 when the list holds
/// another chunk of the doc than the one that stands for it
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Vote {
    pub rank: usize,
    pub add: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Fused {
    pub rank: usize,
    pub path: String,
    pub chunk: i64,
    pub score: f64,
    pub lists: BTreeMap<String, Vote>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reranked {
    pub path: String,
    pub chunk: i64,
    /// Rank in the fused order
    pub before: usize,
    /// The model's score
    pub score: f32,
    /// The score after the blend with the fused rank
    pub blended: f64,
    /// Rank by the blended score, before the boosts
    pub after: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Reranking {
    pub ran: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rows: Vec<Reranked>,
}

/// The factors one row's score was multiplied by. 1 is no change
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Boost {
    pub before: f64,
    pub project: f64,
    pub recency: f64,
    /// Superseded and archived notes
    pub status: f64,
    pub pagerank: f64,
    /// A note dated outside the period the query names
    pub period: f64,
    pub after: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Boosted {
    pub rank: usize,
    pub path: String,
    pub chunk: i64,
    #[serde(flatten)]
    pub boost: Boost,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Dropped {
    pub path: String,
    pub chunk: i64,
    pub why: String,
    /// The doc that stays in its place
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub of: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Final {
    pub rank: usize,
    pub path: String,
    pub chunk: i64,
    pub score: f64,
}

/// How a search ran its full-text lists, and the threads and connections they took beside it
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListThreads {
    /// `lanes`, `sequential` or `inline`
    pub mode: String,
    pub threads: usize,
    pub connections: usize,
}

/// One search, as `TRACE` lines, `brain search --trace` and the evals' trace files carry it
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    pub query: String,
    pub read: Reading,
    pub filters: Filters,
    pub caller: Asker,
    pub lists: Vec<List>,
    /// `ran`, or why the search went without the vector lists
    pub vectors: String,
    #[serde(default)]
    pub lanes: ListThreads,
    pub fused: Vec<Fused>,
    pub rerank: Reranking,
    pub boosted: Vec<Boosted>,
    pub dropped: Vec<Dropped>,
    /// Hits past the token budget, which are served with a short snippet and no neighbouring turns
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shortened: Vec<Dropped>,
    pub hits: Vec<Final>,
    /// Milliseconds per stage, and `total`
    pub ms: BTreeMap<String, u64>,
    /// Microseconds the search spent building this record after its last stage was timed
    #[serde(default)]
    pub trace_us: u64,
    /// Microseconds the vector lists ran, none when they did not run. No stage, so not in `ms`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector_lists_us: Option<u64>,
    /// How the candidate turns of the served-turn pick were scored, none when it did not run
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_scores: Option<TurnScores>,
    /// The candidate turns of the pick it cut and counted, which stops once the budget is full
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turns_cut: Option<usize>,
    /// Microseconds of each part of the `render` stage, in the order they ran
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub render: Vec<Lap>,
}

/// The candidate turns of the served-turn pick by what scored them
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnScores {
    /// Turns scored by their words and their vector
    pub vector: usize,
    /// Turns scored by their words alone, as with no query vector or no vector for their chunk
    pub words: usize,
}

/// One part of a stage and the microseconds it took
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lap {
    pub part: String,
    pub us: u64,
}

/// The parts of one stage, timed only while the trace is on. A part named again adds to its sum,
/// so a part of a loop holds its time over every pass
pub struct Laps {
    last: Option<Instant>,
    parts: Vec<(&'static str, Duration)>,
}

impl Laps {
    /// Times nothing unless `trace` is on
    pub fn of(trace: &Trace) -> Self {
        Self {
            last: trace.on().then(Instant::now),
            parts: Vec::new(),
        }
    }

    /// Adds the time since the last call to `part`
    pub fn lap(&mut self, part: &'static str) {
        let Some(last) = &mut self.last else {
            return;
        };
        let now = Instant::now();
        let took = now - *last;
        *last = now;
        match self.parts.iter_mut().find(|(name, _)| *name == part) {
            Some((_, sum)) => *sum += took,
            None => self.parts.push((part, took)),
        }
    }

    pub fn parts(&self) -> Vec<Lap> {
        self.parts
            .iter()
            .map(|(part, took)| Lap {
                part: (*part).to_string(),
                us: u64::try_from(took.as_micros()).unwrap_or(u64::MAX),
            })
            .collect()
    }
}

impl Record {
    /// Keeps the first `rows` of each list and of each order, for a file with one line per search
    pub fn cut(&mut self, rows: usize) {
        for list in &mut self.lists {
            list.top.truncate(rows);
        }
        self.fused.truncate(rows);
        self.boosted.truncate(rows);
    }

    /// The 1-based rank of the first row of `list` whose path `wanted` accepts
    pub fn rank_in(&self, list: &str, wanted: impl Fn(&str) -> bool) -> Option<usize> {
        self.lists
            .iter()
            .find(|found| found.name == list)?
            .top
            .iter()
            .find(|row| wanted(&row.path))
            .map(|row| row.rank)
    }

    /// True when a query vector came and the vector lists were searched
    pub fn vectors_ran(&self) -> bool {
        self.vectors == RAN
    }
}

struct RawList {
    name: &'static str,
    weight: f64,
    order: Order,
    rows: Vec<(f64, At)>,
    why: Option<&'static str>,
}

#[derive(Default)]
struct Work {
    rows: usize,
    lists: Vec<RawList>,
    fused: Vec<(At, f64)>,
    boosted: Vec<(At, f64)>,
    boosts: Vec<(At, Boost)>,
    /// The chunk, the model's score and the blended score
    scores: Vec<(At, f32, f64)>,
    rerank: (Option<&'static str>, Option<&'static str>),
    reranked: bool,
    dropped: Vec<(At, &'static str, Option<At>)>,
    shortened: Vec<(String, i64)>,
    rendered: Vec<(String, i64)>,
}

/// What a search hands the trace once its last stage is timed
pub struct Done<'a> {
    pub query: &'a str,
    pub read: Reading,
    pub filters: &'a Filters,
    pub vectors: &'a str,
    pub lanes: &'a ListThreads,
    pub hits: &'a [Hit],
    pub times: &'a SearchTimes,
}

/// Filled by a search while it works. Every call but `list` is one branch when the trace is off,
/// and `list` also stores the list's row count for the slow-search warning
pub struct Trace {
    counts: [(&'static str, usize); COUNTED],
    counted: usize,
    caller: Asker,
    work: Option<Box<Work>>,
}

impl Trace {
    pub fn start(ask: Ask) -> Self {
        Self::start_at(ask, debug_level())
    }

    pub(crate) fn start_at(ask: Ask, level: u8) -> Self {
        let rows = ask.rows.or((level >= 2).then_some(TOP));
        Self {
            counts: [("", 0); COUNTED],
            counted: 0,
            caller: ask.caller,
            work: rows.map(|rows| {
                Box::new(Work {
                    rows,
                    ..Work::default()
                })
            }),
        }
    }

    pub fn on(&self) -> bool {
        self.work.is_some()
    }

    pub fn caller(&self) -> Asker {
        self.caller
    }

    /// The rows each list returned, in the order the search named them
    pub fn counts(&self) -> &[(&'static str, usize)] {
        &self.counts[..self.counted]
    }

    /// One list of the fusion. A new list needs this call and nothing else
    pub fn list<R: Row>(
        &mut self,
        name: &'static str,
        weight: f64,
        order: Order,
        rows: &[(f64, R)],
    ) {
        if let Some(slot) = self.counts.get_mut(self.counted) {
            *slot = (name, rows.len());
            self.counted += 1;
        }
        let Some(work) = &mut self.work else {
            return;
        };
        work.lists.push(RawList {
            name,
            weight,
            order,
            rows: rows.iter().map(|(score, row)| (*score, row.at())).collect(),
            why: None,
        });
    }

    /// Why `name` has no rows. A list with rows ran, and the first reason given stays
    pub fn skipped(&mut self, name: &'static str, reason: &'static str) {
        let Some(work) = &mut self.work else {
            return;
        };
        if let Some(list) = work.lists.iter_mut().find(|list| list.name == name)
            && list.rows.is_empty()
            && list.why.is_none()
        {
            list.why = Some(reason);
        }
    }

    /// The pool in its order after `stage`
    pub fn order<R: Row>(&mut self, stage: Stage, rows: &[R]) {
        let Some(work) = &mut self.work else {
            return;
        };
        let snapshot = rows.iter().map(|row| (row.at(), row.score())).collect();
        match stage {
            Stage::Fused => work.fused = snapshot,
            Stage::Boosted => work.boosted = snapshot,
        }
    }

    /// The model's score of each row the reranker read, with `rows` already holding the blend
    pub fn reranked<R: Row>(&mut self, rows: &[R], scores: &[f32]) {
        let Some(work) = &mut self.work else {
            return;
        };
        work.reranked = true;
        work.scores = rows
            .iter()
            .zip(scores)
            .map(|(row, score)| (row.at(), *score, row.score()))
            .collect();
    }

    /// Where the reranker runs, and why it did not when it did not
    pub fn reranker(&mut self, device: Option<&'static str>, why: Option<&'static str>) {
        if let Some(work) = &mut self.work {
            work.rerank = (device, why);
        }
    }

    pub fn boost(&mut self, at: At, boost: Boost) {
        if let Some(work) = &mut self.work {
            work.boosts.push((at, boost));
        }
    }

    /// A row a later pass removed, and the row that stays in its place when there is one
    pub fn dropped<R: Row>(&mut self, row: &R, why: &'static str, of: Option<&R>) {
        if let Some(work) = &mut self.work {
            work.dropped.push((row.at(), why, of.map(Row::at)));
        }
    }

    /// A hit the token budget served short
    pub fn shortened(&mut self, hit: &Hit) {
        if let Some(work) = &mut self.work {
            work.shortened.push((hit.path.clone(), hit.chunk_id));
        }
    }

    /// The hits before the token budget, so the ones it cuts are named
    pub fn rendered(&mut self, hits: &[Hit]) {
        if let Some(work) = &mut self.work {
            work.rendered = hits
                .iter()
                .map(|hit| (hit.path.clone(), hit.chunk_id))
                .collect();
        }
    }

    /// The docs whose paths `finish` needs: the top rows of each list and order, and the dropped
    pub fn docs(&self) -> Vec<(Db, i64)> {
        let Some(work) = &self.work else {
            return Vec::new();
        };
        let mut docs = HashSet::new();
        for list in &work.lists {
            for at in sorted(list).into_iter().take(work.rows).map(|(_, at)| at) {
                docs.insert((at.db, at.doc));
            }
        }
        for (at, _) in work
            .fused
            .iter()
            .take(work.rows)
            .chain(work.boosted.iter().take(work.rows))
        {
            docs.insert((at.db, at.doc));
        }
        for (at, _, _) in &work.scores {
            docs.insert((at.db, at.doc));
        }
        for (at, _, of) in &work.dropped {
            docs.insert((at.db, at.doc));
            if let Some(of) = of {
                docs.insert((of.db, of.doc));
            }
        }
        docs.into_iter().collect()
    }

    /// The record of the search, `None` when the trace is off. `paths` holds the path of each of `docs`
    pub fn finish(self, done: Done<'_>, paths: &HashMap<(Db, i64), String>) -> Option<Record> {
        let work = self.work?;
        let path = |at: &At| paths.get(&(at.db, at.doc)).cloned().unwrap_or_default();
        let lists: Vec<(&RawList, Vec<(f64, At)>)> =
            work.lists.iter().map(|list| (list, sorted(list))).collect();
        let fused = work
            .fused
            .iter()
            .take(work.rows)
            .enumerate()
            .map(|(rank, (at, score))| Fused {
                rank: rank + 1,
                path: path(at),
                chunk: at.chunk,
                score: *score,
                lists: votes(&lists, at),
            })
            .collect();
        let mut by_blend: Vec<&(At, f32, f64)> = work.scores.iter().collect();
        by_blend.sort_by(|a, b| b.2.total_cmp(&a.2));
        let rerank = Reranking {
            ran: work.reranked,
            device: work.rerank.0.map(str::to_string),
            why: work.rerank.1.map(str::to_string),
            rows: work
                .scores
                .iter()
                .enumerate()
                .map(|(before, (at, score, blended))| Reranked {
                    path: path(at),
                    chunk: at.chunk,
                    before: before + 1,
                    score: *score,
                    blended: *blended,
                    after: by_blend
                        .iter()
                        .position(|row| row.0 == *at)
                        .map_or(0, |rank| rank + 1),
                })
                .collect(),
        };
        let boosts: HashMap<At, Boost> = work.boosts.iter().copied().collect();
        let boosted = work
            .boosted
            .iter()
            .take(work.rows)
            .enumerate()
            .filter_map(|(rank, (at, _))| {
                Some(Boosted {
                    rank: rank + 1,
                    path: path(at),
                    chunk: at.chunk,
                    boost: *boosts.get(at)?,
                })
            })
            .collect();
        let mut dropped: Vec<Dropped> = work
            .dropped
            .iter()
            .map(|(at, why, of)| Dropped {
                path: path(at),
                chunk: at.chunk,
                why: (*why).to_string(),
                of: of.as_ref().map(path),
            })
            .collect();
        let served: HashSet<i64> = done.hits.iter().map(|hit| hit.chunk_id).collect();
        for (path, chunk) in &work.rendered {
            if !served.contains(chunk) {
                dropped.push(Dropped {
                    path: path.clone(),
                    chunk: *chunk,
                    why: "token budget".to_string(),
                    of: None,
                });
            }
        }
        Some(Record {
            query: done.query.to_string(),
            read: done.read,
            filters: done.filters.clone(),
            caller: self.caller,
            lists: lists
                .iter()
                .map(|(list, rows)| List {
                    name: list.name.to_string(),
                    weight: list.weight,
                    rows: rows.len(),
                    why: rows
                        .is_empty()
                        .then(|| list.why.unwrap_or("no match").to_string()),
                    top: rows
                        .iter()
                        .take(work.rows)
                        .enumerate()
                        .map(|(rank, (score, at))| ListRow {
                            rank: rank + 1,
                            path: path(at),
                            chunk: at.chunk,
                            score: *score,
                        })
                        .collect(),
                })
                .collect(),
            vectors: done.vectors.to_string(),
            lanes: done.lanes.clone(),
            fused,
            rerank,
            boosted,
            dropped,
            shortened: work
                .shortened
                .iter()
                .map(|(path, chunk)| Dropped {
                    path: path.clone(),
                    chunk: *chunk,
                    why: "past the token budget".to_string(),
                    of: None,
                })
                .collect(),
            hits: done
                .hits
                .iter()
                .enumerate()
                .map(|(rank, hit)| Final {
                    rank: rank + 1,
                    path: hit.path.clone(),
                    chunk: hit.chunk_id,
                    score: hit.score,
                })
                .collect(),
            ms: stage_ms(done.times),
            trace_us: 0,
            vector_lists_us: done
                .times
                .vector_lists
                .map(|took| u64::try_from(took.as_micros()).unwrap_or(u64::MAX)),
            turn_scores: None,
            turns_cut: None,
            render: Vec::new(),
        })
    }
}

/// The rows of a list in the order the fusion ranks them: by score, then database, then chunk
fn sorted(list: &RawList) -> Vec<(f64, At)> {
    let mut rows = list.rows.clone();
    rows.sort_by(|a, b| {
        let by_score = match list.order {
            Order::LowerBetter => a.0.total_cmp(&b.0),
            Order::HigherBetter => b.0.total_cmp(&a.0),
        };
        by_score
            .then_with(|| a.1.db.as_str().cmp(b.1.db.as_str()))
            .then_with(|| a.1.chunk.cmp(&b.1.chunk))
    });
    rows
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "ranks are far below 2^52, so they convert to f64 exactly"
)]
fn votes(lists: &[(&RawList, Vec<(f64, At)>)], at: &At) -> BTreeMap<String, Vote> {
    let mut out = BTreeMap::new();
    for (list, rows) in lists {
        let chunk = rows.iter().position(|(_, row)| row == at);
        let doc = || {
            rows.iter()
                .position(|(_, row)| row.db == at.db && row.doc == at.doc)
        };
        let vote = match chunk {
            Some(rank) => Some(Vote {
                rank: rank + 1,
                add: list.weight / (RRF_K + rank as f64 + 1.0),
            }),
            None => doc().map(|rank| Vote {
                rank: rank + 1,
                add: 0.0,
            }),
        };
        if let Some(vote) = vote {
            out.insert(list.name.to_string(), vote);
        }
    }
    out
}

/// Milliseconds of each stage and `total`, as `/health` names them
pub fn stage_ms(times: &SearchTimes) -> BTreeMap<String, u64> {
    let mut ms: BTreeMap<String, u64> = times
        .stages()
        .into_iter()
        .map(|(stage, took)| (stage.to_string(), millis(took.as_millis())))
        .collect();
    ms.insert("total".to_string(), millis(times.total().as_millis()));
    ms
}

fn millis(ms: u128) -> u64 {
    u64::try_from(ms).unwrap_or(u64::MAX)
}

#[derive(Serialize)]
struct Line<'a> {
    kind: &'static str,
    at: String,
    #[serde(flatten)]
    record: &'a Record,
}

/// One JSON object on one line, for the search log file
pub fn json_line(record: &Record) -> String {
    serde_json::to_string(&Line {
        kind: "trace",
        at: clock::now_utc(),
        record,
    })
    .unwrap_or_default()
}

/// The line `BRAIN_DEBUG=2` prints: `TRACE ` and one JSON object, so `grep '^TRACE '` gives JSONL
pub fn trace_line(record: &Record) -> String {
    format!("TRACE {}", json_line(record))
}

/// A search that took longer than `[search] slow_ms`
#[derive(Debug, Serialize)]
pub struct Slow<'a> {
    pub kind: &'static str,
    pub at: String,
    pub total_ms: u64,
    /// The stage that took the longest
    pub slowest: &'static str,
    pub ms: BTreeMap<String, u64>,
    /// Words in the query
    pub words: usize,
    pub plain: bool,
    pub filters: &'a Filters,
    /// Rows each list returned
    pub rows: BTreeMap<&'static str, usize>,
    /// `ran`, or why the search went without the vector lists
    pub vectors: &'a str,
    pub lanes: &'a ListThreads,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embed_device: Option<String>,
    pub reranked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rerank_device: Option<&'static str>,
    pub caller: Asker,
    pub query: String,
}

/// What the slow line names beside the trace: where the models ran, and whether the search reranked
pub struct Ran {
    pub devices: Devices,
    pub reranked: bool,
}

impl<'a> Slow<'a> {
    pub fn new(trace: &Trace, done: &Done<'a>, ran: Ran) -> Self {
        let slowest = done
            .times
            .stages()
            .into_iter()
            .max_by_key(|(_, took)| *took)
            .map_or("", |(stage, _)| stage);
        Self {
            kind: "slow",
            at: clock::now_utc(),
            total_ms: millis(done.times.total().as_millis()),
            slowest,
            ms: stage_ms(done.times),
            words: done.query.split_whitespace().count(),
            plain: done.read.plain,
            filters: done.filters,
            rows: trace.counts().iter().copied().collect(),
            vectors: done.vectors,
            lanes: done.lanes,
            embed_device: ran.devices.embed,
            reranked: ran.reranked,
            rerank_device: ran.devices.rerank,
            caller: trace.caller(),
            query: done.query.to_string(),
        }
    }

    /// The line for the search log file, with the whole query
    pub fn json_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// The line for stderr, which shows only the start of the query
    pub fn warn_line(&self) -> String {
        let query: String = self.query.chars().take(QUERY_SHOWN).collect();
        let short = serde_json::to_value(self).map(|mut value| {
            value["query"] = query.into();
            value
        });
        format!(
            "warn: slow search {} ms, slowest stage {}: {}",
            self.total_ms,
            self.slowest,
            short.unwrap_or_default()
        )
    }
}

/// The record as text: one section per list, then the fused order with a column per list
pub fn table(record: &Record) -> String {
    let mut out = String::new();
    let read = &record.read;
    let _ = writeln!(
        out,
        "query     {:?} ({})",
        record.query,
        if read.plain { "plain" } else { "operators" }
    );
    for (label, value) in [
        ("required", &read.required),
        ("loose", &read.loose),
        ("rarest", &read.rarest),
        ("ident", &read.identifiers),
        ("trigram", &read.trigram),
    ] {
        if !value.is_empty() {
            let _ = writeln!(out, "{label:<9} {value}");
        }
    }
    if let Some((first, last)) = read.period {
        let _ = writeln!(out, "period    day {first} to {last}");
    }
    let _ = writeln!(
        out,
        "filters   {}",
        serde_json::to_string(&record.filters).unwrap_or_default()
    );
    let _ = writeln!(out, "vectors   {}", record.vectors);
    for list in &record.lists {
        let _ = writeln!(
            out,
            "\n== {}  weight {}  rows {}{}",
            list.name,
            list.weight,
            list.rows,
            list.why
                .as_deref()
                .map(|why| format!("  ({why})"))
                .unwrap_or_default()
        );
        for row in &list.top {
            let _ = writeln!(
                out,
                "{:>4}  {:>10}  {}#{}",
                row.rank,
                raw_score(row.score),
                row.path,
                row.chunk
            );
        }
    }
    let names: Vec<&str> = record
        .lists
        .iter()
        .filter(|list| list.rows > 0)
        .map(|list| list.name.as_str())
        .collect();
    let _ = write!(
        out,
        "\n== fused, before the reranker and the boosts\nrank   score"
    );
    for name in &names {
        let _ = write!(out, "  {name}");
    }
    out.push_str("  path\n");
    for doc in &record.fused {
        let _ = write!(out, "{:>4}  {:.4}", doc.rank, doc.score);
        for name in &names {
            let rank = doc
                .lists
                .get(*name)
                .map_or_else(|| "-".to_string(), |vote| vote.rank.to_string());
            let _ = write!(out, "  {rank:>width$}", width = name.len());
        }
        let _ = writeln!(out, "  {}#{}", doc.path, doc.chunk);
    }
    let rerank = &record.rerank;
    let _ = writeln!(
        out,
        "\n== reranker  {}{}{}",
        if rerank.ran { "ran" } else { "did not run" },
        rerank
            .device
            .as_deref()
            .map(|device| format!("  on {device}"))
            .unwrap_or_default(),
        rerank
            .why
            .as_deref()
            .map(|why| format!("  ({why})"))
            .unwrap_or_default()
    );
    if !rerank.rows.is_empty() {
        out.push_str("before  after    score  blended  path\n");
    }
    for row in &rerank.rows {
        let _ = writeln!(
            out,
            "{:>6}  {:>5}  {:>7.3}  {:>7.4}  {}#{}",
            row.before, row.after, row.score, row.blended, row.path, row.chunk
        );
    }
    out.push_str(
        "\n== boosts\nrank  before  project  recency  status  pagerank  period   after  path\n",
    );
    for row in &record.boosted {
        let boost = &row.boost;
        let _ = writeln!(
            out,
            "{:>4}  {:.4}  {:>7.3}  {:>7.3}  {:>6.3}  {:>8.3}  {:>6.3}  {:.4}  {}#{}",
            row.rank,
            boost.before,
            boost.project,
            boost.recency,
            boost.status,
            boost.pagerank,
            boost.period,
            boost.after,
            row.path,
            row.chunk
        );
    }
    if !record.dropped.is_empty() {
        out.push_str("\n== dropped\n");
    }
    for row in &record.dropped {
        let _ = writeln!(
            out,
            "{}#{}  {}{}",
            row.path,
            row.chunk,
            row.why,
            row.of
                .as_deref()
                .map(|of| format!(" of {of}"))
                .unwrap_or_default()
        );
    }
    if !record.shortened.is_empty() {
        out.push_str("\n== served short\n");
    }
    for row in &record.shortened {
        let _ = writeln!(out, "{}#{}  {}", row.path, row.chunk, row.why);
    }
    out.push_str("\n== final\n");
    for hit in &record.hits {
        let _ = writeln!(
            out,
            "{:>4}  {:.4}  {}#{}",
            hit.rank, hit.score, hit.path, hit.chunk
        );
    }
    let stages: Vec<String> = record
        .ms
        .iter()
        .filter(|(stage, _)| *stage != "total")
        .map(|(stage, ms)| format!("{stage} {ms}"))
        .collect();
    let _ = writeln!(
        out,
        "\nms        total {}, {}",
        record.ms.get("total").copied().unwrap_or(0),
        stages.join(", ")
    );
    if !record.render.is_empty() {
        let parts: Vec<String> = record
            .render
            .iter()
            .map(|lap| format!("{} {}", lap.part, lap.us))
            .collect();
        let _ = writeln!(out, "render us {}", parts.join(", "));
    }
    if let Some(us) = record.vector_lists_us {
        let _ = writeln!(out, "vector lists us {us}");
    }
    if let Some(cut) = record.turns_cut {
        let _ = writeln!(out, "pick cut  {cut} turns");
    }
    out
}

/// A list's raw score. bm25 on a small index is far below 0.0001, which four decimals show as 0
fn raw_score(score: f64) -> String {
    if score != 0.0 && score.abs() < 0.001 {
        format!("{score:.2e}")
    } else {
        format!("{score:.4}")
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    struct Chunk(At, f64);

    impl Row for Chunk {
        fn at(&self) -> At {
            self.0
        }

        fn score(&self) -> f64 {
            self.1
        }
    }

    fn at(doc: i64, chunk: i64) -> At {
        At {
            db: Db::Index,
            doc,
            chunk,
        }
    }

    fn rows(scored: &[(f64, i64)]) -> Vec<(f64, Chunk)> {
        scored
            .iter()
            .map(|(score, doc)| (*score, Chunk(at(*doc, *doc * 10), *score)))
            .collect()
    }

    fn times() -> SearchTimes {
        SearchTimes {
            fts: Duration::from_millis(3),
            rerank: Duration::from_millis(40),
            vector_lists: Some(Duration::from_millis(7)),
            ..SearchTimes::default()
        }
    }

    fn record(ask: Ask) -> Option<Record> {
        let mut trace = Trace::start_at(ask, 0);
        trace.list(
            "notes",
            1.0,
            Order::LowerBetter,
            &rows(&[(-1.0, 2), (-3.0, 1)]),
        );
        trace.list("sessions", 1.0, Order::LowerBetter, &rows(&[]));
        trace.skipped("sessions", "the source filter leaves no sessions");
        trace.skipped("notes", "never shown, the list has rows");
        trace.list("vector_notes", 1.0, Order::HigherBetter, &rows(&[(0.9, 2)]));
        // Doc 2 is also found by its name, and the title list carries its first chunk, 5
        trace.list(
            "title",
            2.0,
            Order::HigherBetter,
            &[(1.0, Chunk(at(2, 5), 1.0))],
        );
        let pool = [Chunk(at(2, 20), 0.03), Chunk(at(1, 10), 0.016)];
        trace.order(Stage::Fused, &pool);
        trace.dropped(&pool[1], "near-duplicate", Some(&pool[0]));
        let filters = Filters::default();
        let paths = trace
            .docs()
            .into_iter()
            .map(|(db, doc)| ((db, doc), format!("vault/{doc}.md")))
            .collect();
        trace.finish(
            Done {
                query: "a \"quoted\" query\nwith a line break",
                read: Reading::default(),
                filters: &filters,
                vectors: "ran",
                lanes: &ListThreads::default(),
                hits: &[],
                times: &times(),
            },
            &paths,
        )
    }

    #[test]
    fn a_trace_that_is_off_keeps_the_counts_and_gives_no_record() {
        let mut trace = Trace::start_at(Ask::default(), 0);
        trace.list("notes", 1.0, Order::LowerBetter, &rows(&[(-1.0, 2)]));
        assert!(!trace.on(), "nobody asked for a trace");
        assert_eq!(trace.counts(), [("notes", 1)]);
        assert!(trace.docs().is_empty(), "an off trace names no doc");
        assert!(
            record(Ask::default()).is_none(),
            "an off trace has no record"
        );
        assert!(
            Trace::start_at(Ask::default(), 2).on(),
            "BRAIN_DEBUG=2 traces every search"
        );
        assert_eq!(
            [None, Some("1"), Some("2"), Some("trace")].map(level_of),
            [0, 1, 2, 2]
        );
    }

    #[test]
    fn the_record_ranks_each_list_and_names_a_docs_place_in_each() {
        let record = record(Ask {
            rows: Some(TOP),
            lists: None,
            caller: Asker::Mcp,
        })
        .expect("the trace is on");
        let notes = &record.lists[0];
        let order: Vec<(usize, &str)> = notes
            .top
            .iter()
            .map(|row| (row.rank, row.path.as_str()))
            .collect();
        assert_eq!(
            order,
            [(1, "vault/1.md"), (2, "vault/2.md")],
            "bm25 is lower for a better match"
        );
        assert_eq!(notes.why, None, "a list with rows ran");
        assert_eq!(
            record.lists[1].why.as_deref(),
            Some("the source filter leaves no sessions")
        );
        let top = &record.fused[0];
        assert_eq!(top.path, "vault/2.md");
        assert_eq!(top.lists["notes"].rank, 2);
        assert_eq!(top.lists["vector_notes"].rank, 1);
        assert!(!top.lists.contains_key("sessions"), "{:?}", top.lists);
        // The body chunk stands for the doc, so the title's vote for the first chunk adds nothing
        assert_eq!(top.chunk, 20);
        assert_eq!(top.lists["title"].rank, 1);
        assert!(top.lists["title"].add.abs() < 1e-12);
        assert!((top.lists["vector_notes"].add - 1.0 / 61.0).abs() < 1e-12);
        assert_eq!(
            record.rank_in("notes", |path| path == "vault/2.md"),
            Some(2)
        );
        assert_eq!(record.rank_in("sessions", |_| true), None);
        assert_eq!(record.dropped[0].of.as_deref(), Some("vault/2.md"));
        assert_eq!(record.caller, Asker::Mcp);
        // The vector lists ran beside the lists, so their time is a fact and no part of the total
        assert_eq!(record.ms["total"], 43);
        assert_eq!(record.vector_lists_us, Some(7000));
    }

    #[test]
    fn a_trace_line_is_one_json_object_on_one_line() {
        let record = record(Ask {
            rows: Some(TOP),
            lists: None,
            caller: Asker::Http,
        })
        .expect("the trace is on");
        let line = trace_line(&record);
        assert_eq!(line.lines().count(), 1, "{line}");
        let json = line
            .strip_prefix("TRACE ")
            .expect("the line starts with TRACE");
        let value: serde_json::Value = serde_json::from_str(json).expect("the rest is JSON");
        assert_eq!(value["kind"], "trace");
        assert_eq!(value["query"], "a \"quoted\" query\nwith a line break");
        assert_eq!(value["lists"][0]["name"], "notes");
        let back: Record = serde_json::from_str(json).expect("a reader parses it as a record");
        assert_eq!(back.lists.len(), 4);
        let text = table(&record);
        assert!(text.contains("== notes  weight 1  rows 2"), "{text}");
        assert!(
            text.contains("== sessions  weight 1  rows 0  (the source filter leaves no sessions)"),
            "{text}"
        );
    }

    #[test]
    fn the_slow_line_on_stderr_cuts_the_query_and_the_file_line_keeps_it() {
        let mut trace = Trace::start_at(Ask::default(), 0);
        trace.list("notes", 1.0, Order::LowerBetter, &rows(&[(-1.0, 2)]));
        let filters = Filters::default();
        let query = "word ".repeat(40);
        let took = times();
        let lanes = ListThreads::default();
        let slow = Slow::new(
            &trace,
            &Done {
                query: &query,
                read: Reading::default(),
                filters: &filters,
                vectors: "query vector late",
                lanes: &lanes,
                hits: &[],
                times: &took,
            },
            Ran {
                devices: Devices::default(),
                reranked: false,
            },
        );
        assert_eq!(slow.slowest, "rerank");
        assert_eq!(slow.words, 40);
        let file: serde_json::Value = serde_json::from_str(&slow.json_line()).unwrap();
        assert_eq!(file["query"], query.as_str());
        assert_eq!(file["rows"]["notes"], 1);
        let warn = slow.warn_line();
        assert!(
            warn.starts_with("warn: slow search 43 ms, slowest stage rerank: "),
            "{warn}"
        );
        assert!(
            !warn.contains(&query),
            "stderr shows the whole query: {warn}"
        );
        assert!(warn.contains(&query[..QUERY_SHOWN]), "{warn}");
    }
}
