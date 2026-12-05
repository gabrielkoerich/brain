#[cfg(test)]
use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::Builder;
use std::time::{Duration, Instant, SystemTime};
use std::{panic, result, thread};

use anyhow::{Error, Result, anyhow};
use rusqlite::Connection;

use super::evidence::{
    TurnWeights, answer_only, best_turns, evidence_for, hit_from, note_line, parent_of,
    reads_session, serve_pick, serving, session_chunks, trim_budget, turn_snippet,
};
use super::period::{named_period, named_span};
use super::rank::{
    best_line, boost_parts, boosted_score, chunk_vectors_for, dated, drop_near_duplicates, excerpt,
    fill_snippets, final_order, fuse, knn_candidates, link_edges, load_pooled, merge_higher_better,
    merge_lower_better, pagerank, pagerank_multiplier, rank_chunks, rerank, scan_chunks,
    session_docs, titled,
};
#[cfg(test)]
use super::tests;
use super::trace::{self, Laps, ListThreads, Order, Row, Stage, Trace};
use super::{
    After, Around, Candidate, EVIDENCE_ENDS, LaneSetting, PickAsk, PlacedTurn, RankFilter,
    ReadSession, SECOND_TURN_HITS, SESSION_WINDOW, SearchResponse, Serving, TOKEN_BUDGET,
    TURN_TOKENS, Tables, Terms, after_search, db_path, dbs_for, identifiers, meaning_words,
    slow_after, spent, tables_for, validate,
};
use crate::config::Config;
use crate::store::acl::{Access, AclDeny};
use crate::store::db::{PendingVector, QueryVector, Writer};
use crate::store::filters::{DEFAULT_LIMIT, DETAILED_HITS, Filters, QUERY_VECTOR_WAIT, filter_sql};
use crate::store::jobs::{SearchRecord, SearchTimes};
use crate::store::sqlite::{Db, Reader};
use crate::{
    config,
    store::{catalog, split, sqlite, vector},
    text::chunk,
};

/// A note named for the query is what it asks for more often than its body's words alone show,
/// so the title list counts twice. On webapp's job queries 2 beat 1 and 3 did not beat 2
pub(super) const TITLE_WEIGHT: f64 = 2.0;

/// A chunk that holds the exact path, constant or number a query names is what it asks for far
/// more often than a chunk that shares its common words, so the identifier lists count twice
const IDENT_WEIGHT: f64 = 2.0;

/// A query that names a time, such as "today journal", asks for that time first, so the notes
/// dated in it count for two lists in the fusion
const DATED_WEIGHT: f64 = 2.0;

/// What a note dated outside the period a query names keeps of its score
const OUT_OF_PERIOD: f64 = 0.3;

/// The reranker answers by this long after the search starts, leaving the boosts, the session
/// evidence and the render 100 ms of the 500 ms a search may take
pub(super) const RERANK_ENDS: Duration = Duration::from_millis(400);

pub(super) const DETAILED_TURNS: usize = 3;

/// The first hits of a search choose their turn from the chunks of their session around the one
/// that ranked. It is the default limit, so every hit of a default search costs one more query
const SESSION_READ_HITS: usize = DEFAULT_LIMIT;

/// The first hits whose sessions the turn pick reads, past the default limit for a caller that
/// asks for more hits
const PICK_SESSIONS: usize = 15;

/// Query embeds that searches wait on beside their lists. A search past it waits once its lists are
/// done, as before, so an embedder that never answers holds at most this many threads
const VECTOR_WAITERS: usize = 32;

static WAITERS: AtomicUsize = AtomicUsize::new(0);

/// One waiter fewer when its thread ends, or when it never started
struct Waiter;

impl Drop for Waiter {
    fn drop(&mut self) {
        WAITERS.fetch_sub(1, AtomicOrdering::SeqCst);
    }
}

/**
 * Meaning words from which a search runs its full-text lists in lanes. With one word each table
 * ranks once, since `ranked_widely` skips the OR pass when the loose words are the required ones.
 * From two words the OR pass runs whenever the AND pass comes short of `depth`, and the session
 * table first counts the words for `rarest`. From four the AND of every word rarely fills `depth`,
 * so both passes run on both tables and the OR's matches grow with each word. The bench measured
 * no difference between this bound and lanes for every search
 **/
pub(super) const LANE_WORDS: usize = 4;

/// How the lists are spread. A search uses `Auto`, and the tests choose the others to compare them
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "only the tests choose a way other than Auto")
)]
pub(super) enum LaneSwitch {
    /// Lanes for a search of `LANE_WORDS` meaning words or more, or with a line, section or task check
    Auto,
    /// Lanes for every search
    Always,
    /// One thread runs every list beside the vector lists
    Never,
    /// The search thread runs every list, then the vector lists
    Inline,
}

/// How one search runs its full-text lists. Every way runs the same lists with the same SQL
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Spread {
    /// Each lane of each file on a thread and a connection of its own
    Lanes,
    /// One thread runs every list one after another, with one connection per file, while the search
    /// thread runs the vector lists
    Sequential,
    /// The search thread runs every list on its own connections, then the vector lists
    Inline,
}

impl Spread {
    fn name(self) -> &'static str {
        match self {
            Self::Lanes => "lanes",
            Self::Sequential => "sequential",
            Self::Inline => "inline",
        }
    }
}

/// The lane setting of a search, which a test replaces for its thread
pub(super) fn lane_setting() -> LaneSetting {
    #[cfg(test)]
    if let Some(setting) = tests::LANES.with(Cell::get) {
        return setting;
    }

    LaneSetting {
        switch: LaneSwitch::Auto,
        words: LANE_WORDS,
    }
}

/**
 * How a search runs its full-text lists, decided before they start. Lanes save wall time where the
 * lists are long: `words` meaning words or more, or a line, section or task check, which ranks
 * 2,000 rows a list. Below that they cost CPU for a few milliseconds, so one thread runs the lists
 * while the search thread runs the vector lists. With no vector coming there is nothing to run
 * beside them, and the search thread runs them itself
 **/
pub(super) fn spread_for(setting: LaneSetting, terms: &Terms<'_>, vector: &Vector) -> Spread {
    let long = terms.ops.checks_chunks() || meaning_words(terms.rank).len() >= setting.words;
    let beside = matches!(vector, Vector::Beside);
    match setting.switch {
        LaneSwitch::Always => Spread::Lanes,
        LaneSwitch::Auto if long => Spread::Lanes,
        LaneSwitch::Auto | LaneSwitch::Never if beside => Spread::Sequential,
        LaneSwitch::Auto | LaneSwitch::Never | LaneSwitch::Inline => Spread::Inline,
    }
}

/// Where a search stands with its query vector
pub(super) enum Vector {
    /// The query has no words to embed
    NotAsked,
    /// A thread of its own waits for it and sends it on the search's channel
    Beside,
    /// The search waits for it once its lists are done
    After(PendingVector),
    /// The answer and when the search had it
    Got(Result<QueryVector>, Instant),
}

/// What the lanes and the query vector send the search
enum Event {
    Lane(Box<LaneDone>),
    Vector(Result<QueryVector>),
}

/**
 * Waits for the query vector on a thread of its own, which sends it on `tx` with no deadline: the
 * search keeps the deadline and counts the fallback. Past `VECTOR_WAITERS`, or with no thread, the
 * search waits once its lists are done, and with no thread it asks again, since the first ask went
 * with the closure
 **/
fn wait_beside(writer: &Writer, rank: &str, sent: PendingVector, tx: &Sender<Event>) -> Vector {
    if WAITERS.fetch_add(1, AtomicOrdering::SeqCst) >= VECTOR_WAITERS {
        WAITERS.fetch_sub(1, AtomicOrdering::SeqCst);
        return Vector::After(sent);
    }

    let waiter = Waiter;
    let tx = tx.clone();
    let spawned = Builder::new().name("query-vector".into()).spawn(move || {
        let _waiter = waiter;
        let _ = tx.send(Event::Vector(sent.wait(Duration::MAX)));
    });
    match spawned {
        Ok(_) => Vector::Beside,
        Err(_) => match writer.send_query(rank) {
            Ok(sent) => Vector::After(sent),
            Err(err) => Vector::Got(Err(err), Instant::now()),
        },
    }
}

/// Whether a file's full-text split is still being built, while `chunks_fts` holds every session chunk
#[derive(Clone, Copy, PartialEq, Eq)]
enum Split {
    Done,
    Building,
}

/// The lists one read connection runs beside the other lanes of its search
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Lane {
    /// The word list of the notes, then the trigram list, which runs only when the word list came short
    Notes,
    Sessions,
    /// The identifier, title and dated lists
    Named,
}

/// One lane of one file
#[derive(Clone, Copy)]
struct LaneJob {
    /// The file's place in `dbs_for`
    at: usize,
    db: Db,
    lane: Lane,
    split: Split,
}

/// What every lane of a search reads
struct LaneAsk<'a> {
    terms: &'a Terms<'a>,
    named: &'a str,
    filters: &'a Filters,
    access: &'a Access,
    filter: &'a RankFilter,
    tables: &'a Tables,
    depth: usize,
}

/// A lane's lists, or the list that failed by its step in the order the lists ran one after another
type LaneResult = result::Result<DbLists, (u8, Error)>;

/// A thread of lists that ended, with its connections unless a panic left one mid-query
struct LaneDone {
    out: thread::Result<Vec<(LaneJob, LaneResult)>>,
    /// Each connection by the file's place and the first lane it ran
    conns: Vec<(usize, Lane, Reader)>,
    done: Instant,
    /// The test counters the lane's thread added
    #[cfg(test)]
    counted: (usize, usize),
}

/**
 * A list that failed. `at` is the file's place and the list's step in the order the lists ran one
 * after another, so the search returns the error it returned when they did
 **/
struct ListFailed {
    at: (usize, u8),
    err: Error,
}

/// The full-text lists of one file, or of every file in the order of `dbs_for`
#[derive(Default)]
struct DbLists {
    notes: Vec<(f64, Candidate)>,
    sessions: Vec<(f64, Candidate)>,
    tri: Vec<(f64, Candidate)>,
    title: Vec<(f64, Candidate)>,
    dated: Vec<(f64, Candidate)>,
    ident: Vec<(f64, Candidate)>,
    ident_sessions: Vec<(f64, Candidate)>,
}

impl DbLists {
    /// Puts `other`'s rows after these, list by list
    fn add(&mut self, other: Self) {
        self.notes.extend(other.notes);
        self.sessions.extend(other.sessions);
        self.tri.extend(other.tri);
        self.title.extend(other.title);
        self.dated.extend(other.dated);
        self.ident.extend(other.ident);
        self.ident_sessions.extend(other.ident_sessions);
    }
}

/// The lanes a file needs, each skipped when it has no list to run
fn lanes_for(ask: &LaneAsk<'_>, split: Split) -> Vec<Lane> {
    let tables = ask.tables;
    if ask.terms.word.is_empty() {
        return vec![Lane::Notes];
    }

    let building = split == Split::Building;
    let mut lanes = Vec::new();
    if building || tables.notes {
        lanes.push(Lane::Notes);
    }
    if !building && tables.sessions {
        lanes.push(Lane::Sessions);
    }
    if tables.notes || (!building && !ask.named.is_empty() && tables.sessions) {
        lanes.push(Lane::Named);
    }
    lanes
}

/**
 * Runs one lane's lists with the SQL, filters and limits each had when they ran one after another.
 * The steps number them in that order: 1 the notes, 2 the sessions, 3 and 4 the identifiers, 5
 * the title, 6 the dated list and 7 the trigram list
 **/
fn run_lane(conn: &Connection, job: &LaneJob, ask: &LaneAsk<'_>) -> LaneResult {
    #[cfg(test)]
    tests::lane_starts(ask.terms.rank);
    let Terms {
        raw: query,
        rank,
        word,
        loose,
        tri,
        ops,
    } = *ask.terms;
    let (db, tables, filter, depth) = (job.db, ask.tables, ask.filter, ask.depth);
    let building = job.split == Split::Building;
    let words = Words { word, loose };
    let step = |step: u8| move |err: Error| (step, err);
    let mut out = DbLists::default();
    match job.lane {
        Lane::Notes if word.is_empty() => {
            out.notes =
                scan_chunks(conn, db, ask.filters, ask.access, ops, depth).map_err(step(1))?;
        }
        Lane::Notes => {
            if building || tables.notes {
                ranked_widely(
                    conn,
                    db,
                    "chunks_fts",
                    words,
                    filter,
                    depth,
                    None,
                    &mut out.notes,
                )
                .map_err(step(1))?;
            }
            // The trigram index is for what the word index cannot find, a partial word or a path
            if tables.notes && !tri.is_empty() && out.notes.len() < depth {
                out.tri = rank_chunks(conn, db, "chunks_tri", tri, filter, depth, None)
                    .map_err(step(7))?;
            }
        }
        Lane::Sessions => {
            let window = Some(SESSION_WINDOW);
            ranked_widely(
                conn,
                db,
                "session_fts",
                words,
                filter,
                depth,
                window,
                &mut out.sessions,
            )
            .map_err(step(2))?;
        }
        Lane::Named => {
            if !ask.named.is_empty() && !building {
                if tables.notes {
                    out.ident = rank_chunks(conn, db, "chunks_fts", ask.named, filter, depth, None)
                        .map_err(step(3))?;
                }
                if tables.sessions {
                    let window = Some(SESSION_WINDOW);
                    out.ident_sessions =
                        rank_chunks(conn, db, "session_fts", ask.named, filter, depth, window)
                            .map_err(step(4))?;
                }
            }
            if tables.notes {
                out.title = titled(conn, db, rank, filter, depth).map_err(step(5))?;
                if let Some(span) = named_period(query, ask.filters) {
                    out.dated = dated(conn, db, &span, filter, depth).map_err(step(6))?;
                }
            }
        }
    }
    Ok(out)
}

/// The vector lists and why a file had none to scan
#[derive(Default)]
struct Knn {
    notes: Vec<(f64, Candidate)>,
    sessions: Vec<(f64, Candidate)>,
    /// The rows a deeper scan for an eval's `--depth` adds past `notes` and `sessions`, for the trace
    deeper_notes: Vec<(f64, Candidate)>,
    deeper_sessions: Vec<(f64, Candidate)>,
    unscanned: Option<&'static str>,
    failed: Option<String>,
}

/// Puts the vector rows of `hits` in `sessions` or `notes`, leaving out the chunks in `skip`
fn split_knn(
    conn: &Connection,
    db: Db,
    hits: &[vector::Match],
    skip: &HashSet<i64>,
    notes: &mut Vec<(f64, Candidate)>,
    sessions: &mut Vec<(f64, Candidate)>,
) -> Result<()> {
    let rows = knn_candidates(conn, db, hits)?;
    let in_sessions = session_docs(conn, &rows)?;
    for row in rows {
        if skip.contains(&row.1.chunk_id) {
            continue;
        }

        if in_sessions.contains(&row.1.doc_id) {
            sessions.push(row);
        } else {
            notes.push(row);
        }
    }
    Ok(())
}

/**
 * The vector lists of every file the search opened, on its main connection of each. With `deep`
 * a second scan of that many rows fills the deeper lists. It is a scan of its own because a scan
 * of more rows scores more candidates, which can change its first `pool` rows
 **/
fn knn_lists(
    conns: &HashMap<Db, Reader>,
    opened: &[(Db, PathBuf)],
    query_vec: &[i8],
    filters: &Filters,
    access: &Access,
    pool: usize,
    deep: Option<usize>,
) -> Result<Knn> {
    let mut found = Knn::default();
    for (db, path) in opened {
        let conn = &conns[db];
        match vector::knn_on(conn, path, query_vec, filters, access, pool) {
            Ok(Some(hits)) if !hits.is_empty() => {
                let none = HashSet::new();
                split_knn(
                    conn,
                    *db,
                    &hits,
                    &none,
                    &mut found.notes,
                    &mut found.sessions,
                )?;
                // A deeper scan that fails fails the eval, so its absent rows are never a guess
                let more = match deep {
                    Some(deep) => vector::knn_on(conn, path, query_vec, filters, access, deep)?,
                    None => None,
                };
                if let Some(more) = more {
                    let served: HashSet<i64> = hits.iter().map(|hit| hit.chunk_id).collect();
                    split_knn(
                        conn,
                        *db,
                        &more,
                        &served,
                        &mut found.deeper_notes,
                        &mut found.deeper_sessions,
                    )?;
                }
            }
            // A file with no vectors to scan left its chunks out of the vector lists
            Ok(None) if found.unscanned.is_none() => found.unscanned = vector::missing(conn, path),
            Ok(_) => {}
            Err(err) => {
                found
                    .failed
                    .get_or_insert(format!("{}: {err:#}", path.display()));
            }
        }
    }
    Ok(found)
}

/// The files with at least `depth` rows in `rows`
fn files_with(rows: &[(f64, Candidate)], depth: usize) -> HashSet<Db> {
    let mut counts: HashMap<Db, usize> = HashMap::new();
    for (_, cand) in rows {
        *counts.entry(cand.db).or_default() += 1;
    }
    counts
        .into_iter()
        .filter(|(_, count)| *count >= depth)
        .map(|(db, _)| db)
        .collect()
}

/**
 * Keeps the first `depth` rows of each file, the rows its lists return without an eval's
 * `--depth`. A list keeps each file's rows in its order, and a deeper SQL limit only adds rows
 * past the first `depth`, so the cut gives the fusion the rows it gets without the flag
 **/
fn first_of_each_file(rows: &mut Vec<(f64, Candidate)>, depth: usize) {
    let mut kept: HashMap<Db, usize> = HashMap::new();
    rows.retain(|(_, cand)| {
        let count = kept.entry(cand.db).or_default();
        *count += 1;
        *count <= depth
    });
}

pub(super) fn search_fts(
    config: &Config,
    writer: &Writer,
    terms: &Terms<'_>,
    filters: &Filters,
    access: &Access,
) -> Result<SearchResponse> {
    let Terms {
        raw: query,
        rank,
        word,
        loose,
        tri,
        ops,
    } = *terms;
    validate(config, filters)?;
    if !access.has_read() {
        return Err(AclDeny.into());
    }
    access.check_filters(filters.scope.as_deref(), filters.project.as_deref())?;

    let limit = filters.limit.max(1);
    // Keep enough chunks per list that fusion, MMR and the budget still have a pool
    let pool = (limit * 5).max(50);
    // A line, section or task check runs on the chunk text, so it needs a deeper list to find a match
    let depth = if ops.checks_chunks() {
        pool.max(2000)
    } else {
        pool
    };
    // An eval's `--depth` fetches deeper for the trace alone. A chunk check keeps its own depth,
    // since it filters the rows before the cut back to `depth` would run
    let deep = match filters.debug.lists {
        Some(rows) if rows > depth && !ops.checks_chunks() => Some(rows),
        _ => None,
    };
    let mut times = SearchTimes::default();
    let started = Instant::now();
    let mut vectors_skipped = false;
    // Why a list of vectors is missing, when a failure and not the setup is the cause
    let mut vectors_failed: Option<String> = None;
    let mut trace = Trace::start(filters.debug);
    // Each list and the query vector report on one channel, so the vector lists run once it comes
    let (tx, rx) = mpsc::channel();
    // The query embeds while full-text runs
    let mut vector = match (!word.is_empty()).then(|| writer.send_query(rank)) {
        None => Vector::NotAsked,
        Some(Err(err)) => Vector::Got(Err(err), started),
        Some(Ok(sent)) => wait_beside(writer, rank, sent, &tx),
    };
    let asked = !matches!(vector, Vector::NotAsked);
    #[cfg(test)]
    tests::FTS_STARTS.lock().unwrap().push(rank.to_string());

    let named = if ops.is_plain() {
        identifiers(query, loose)
    } else {
        String::new()
    };
    let mut candidates: HashMap<(Db, i64), Candidate> = HashMap::new();
    let mut conns: HashMap<Db, Reader> = HashMap::new();
    let mut opened = Vec::new();
    let tables = tables_for(filters);
    let filter = RankFilter {
        sql: filter_sql(filters, access),
        narrow: vector::narrows(filters, access),
    };
    let ask = LaneAsk {
        terms,
        named: &named,
        filters,
        access,
        filter: &filter,
        tables: &tables,
        depth: deep.unwrap_or(depth),
    };
    // The lists of each file in the order of `dbs_for`, and the lists that failed
    let mut found: Vec<DbLists> = Vec::new();
    let mut failed: Vec<ListFailed> = Vec::new();
    let mut jobs: Vec<LaneJob> = Vec::new();
    for (at, db) in dbs_for(filters.scope.as_deref(), access)
        .into_iter()
        .enumerate()
    {
        let path = db_path(config, db);
        let conn = match sqlite::reader(&path) {
            Ok(conn) => conn,
            Err(err) => {
                failed.push(ListFailed { at: (at, 0), err });
                break;
            }
        };
        // Until the split is done, chunks_fts still holds every session chunk
        let split = if word.is_empty() {
            Split::Done
        } else {
            match split::building(&conn) {
                Ok(true) => Split::Building,
                Ok(false) => Split::Done,
                Err(err) => {
                    failed.push(ListFailed { at: (at, 0), err });
                    break;
                }
            }
        };
        jobs.extend(lanes_for(&ask, split).into_iter().map(|lane| LaneJob {
            at,
            db,
            lane,
            split,
        }));
        found.push(DbLists::default());
        opened.push((db, path));
        conns.insert(db, conn);
    }

    let spread = spread_for(lane_setting(), terms, &vector);
    // What the lists took past the search thread, for the trace
    let (mut threads, mut taken) = (0usize, 0usize);
    // The connections the lanes used, given back to the thread's cache once the search is done
    let mut spare: Vec<(usize, Lane, Reader)> = Vec::new();
    let mut knn: Option<Result<Knn>> = None;
    let mut fts_end = started;
    let mut embed_late = false;
    thread::scope(|scope| {
        let mut running = 0;
        let mut inline = Vec::new();
        let runs = match spread {
            Spread::Lanes => jobs.into_iter().map(|job| vec![job]).collect(),
            Spread::Sequential if !jobs.is_empty() => vec![jobs],
            Spread::Sequential | Spread::Inline => {
                inline = jobs;
                Vec::new()
            }
        };
        for run in runs {
            // A run that gets no connection or no thread runs here after the others
            let mut firsts: Vec<(usize, Lane)> = run.iter().map(|job| (job.at, job.lane)).collect();
            // The jobs of a file are next to each other, so this keeps each file's first lane
            firsts.dedup_by_key(|(at, _)| *at);
            let run_conns: Vec<(usize, Lane, Reader)> = firsts
                .iter()
                .map_while(|&(at, lane)| {
                    sqlite::reader(&opened[at].1)
                        .ok()
                        .map(|conn| (at, lane, conn))
                })
                .collect();
            if run_conns.len() < firsts.len() {
                inline.extend(run);
                continue;
            }

            let took = run_conns.len();
            let tx = tx.clone();
            let ask = &ask;
            let jobs = run.clone();
            let spawned =
                Builder::new()
                    .name("search-list".into())
                    .spawn_scoped(scope, move || {
                        let out = panic::catch_unwind(AssertUnwindSafe(|| {
                            jobs.iter()
                                .map(|job| {
                                    let conn = run_conns
                                        .iter()
                                        .find(|(at, _, _)| *at == job.at)
                                        .map(|(_, _, conn)| conn)
                                        .expect("a connection for each file of the run");
                                    (*job, run_lane(conn, job, ask))
                                })
                                .collect::<Vec<_>>()
                        }));
                        let done = Instant::now();
                        // A connection a panic left mid-query is not reused
                        let conns = if out.is_ok() { run_conns } else { Vec::new() };
                        let _ = tx.send(Event::Lane(Box::new(LaneDone {
                            out,
                            conns,
                            done,
                            #[cfg(test)]
                            counted: tests::lane_counts(),
                        })));
                    });
            match spawned {
                Ok(_) => {
                    running += 1;
                    threads += 1;
                    taken += took;
                }
                Err(_) => inline.extend(run),
            }
        }
        drop(tx);
        for job in inline {
            match run_lane(&conns[&job.db], &job, &ask) {
                Ok(lists) => found[job.at].add(lists),
                Err((step, err)) => failed.push(ListFailed {
                    at: (job.at, step),
                    err,
                }),
            }
        }
        fts_end = Instant::now();
        let mut deadline = None;
        // Wait for every lane, and for the vector once they are done while it may still come in time
        while running > 0 || (matches!(vector, Vector::Beside) && failed.is_empty()) {
            let event = if running > 0 {
                rx.recv().ok()
            } else {
                let end = *deadline.get_or_insert(fts_end + filters.vector_wait);
                match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
                    Ok(event) => Some(event),
                    Err(RecvTimeoutError::Timeout) => {
                        embed_late = true;
                        vector = Vector::Got(Ok(QueryVector::TimedOut), Instant::now());
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => None,
                }
            };
            match event {
                Some(Event::Lane(done)) => {
                    running -= 1;
                    fts_end = fts_end.max(done.done);
                    #[cfg(test)]
                    tests::add_lane_counts(done.counted);
                    let LaneDone { out, conns, .. } = *done;
                    let ran = match out {
                        Ok(ran) => ran,
                        Err(panicked) => panic::resume_unwind(panicked),
                    };
                    for (job, out) in ran {
                        match out {
                            Ok(lists) => found[job.at].add(lists),
                            Err((step, err)) => failed.push(ListFailed {
                                at: (job.at, step),
                                err,
                            }),
                        }
                    }
                    spare.extend(conns);
                }
                Some(Event::Vector(answer)) => {
                    if let Ok(QueryVector::Ready(query_vec)) = &answer
                        && failed.is_empty()
                    {
                        let from = Instant::now();
                        knn = Some(knn_lists(
                            &conns, &opened, query_vec, filters, access, pool, deep,
                        ));
                        times.vector_lists = Some(from.elapsed());
                        #[cfg(test)]
                        tests::knn_ran(rank);
                    }
                    vector = Vector::Got(answer, Instant::now());
                }
                // Each lane sends before it ends, so only the vector's thread can be gone
                None => {
                    if running > 0 {
                        failed.push(ListFailed {
                            at: (usize::MAX, 0),
                            err: anyhow!("a search list stopped"),
                        });
                        running = 0;
                    }
                    vector = Vector::Got(Err(anyhow!("the query vector stopped")), Instant::now());
                }
            }
        }
    });
    if let Some(first) = failed.into_iter().min_by_key(|failed| failed.at) {
        return Err(first.err);
    }
    let lanes = ListThreads {
        mode: spread.name().to_string(),
        threads,
        connections: taken,
    };
    #[cfg(test)]
    tests::spread_was(&lanes);

    if let Vector::After(sent) = vector {
        vector = Vector::Got(sent.wait(filters.vector_wait), Instant::now());
    }
    let (answer, got_at) = match vector {
        Vector::Got(answer, at) => (Some(answer), Some(at)),
        _ => (None, None),
    };
    let query_vec = match answer {
        Some(Ok(QueryVector::Ready(vector))) => Some(vector),
        Some(Ok(QueryVector::TimedOut)) => {
            vectors_skipped = true;
            None
        }
        Some(Ok(QueryVector::Unavailable)) => {
            // A writer with no embedder, as the CLI's, searches keywords by design
            if writer.has_embedder() {
                vectors_failed = Some(trace::NO_QUERY_VECTOR.into());
            }
            None
        }
        Some(Err(err)) => {
            vectors_failed = Some(format!("{err:#}"));
            None
        }
        None => None,
    };
    // The vector came after the lists, so the vector lists run now
    if knn.is_none()
        && let Some(query_vec) = query_vec.as_deref()
    {
        let from = Instant::now();
        knn = Some(knn_lists(
            &conns, &opened, query_vec, filters, access, pool, deep,
        ));
        times.vector_lists = Some(from.elapsed());
    }
    let mut unscanned = None;
    let (mut knn_rows, mut knn_session_rows) = (Vec::new(), Vec::new());
    let (mut deeper_rows, mut deeper_session_rows) = (Vec::new(), Vec::new());
    if let Some(knn) = knn {
        let knn = knn?;
        knn_rows = knn.notes;
        knn_session_rows = knn.sessions;
        deeper_rows = knn.deeper_notes;
        deeper_session_rows = knn.deeper_sessions;
        unscanned = knn.unscanned;
        if let Some(why) = knn.failed {
            vectors_failed.get_or_insert(why);
        }
    }
    // The stages add up to the wall time: the lists, the wait past them and the vector lists past both
    let end = Instant::now();
    times.fts = fts_end.saturating_duration_since(started);
    times.query_vector = got_at.map_or(Duration::ZERO, |at| at.saturating_duration_since(fts_end));
    times.vectors = end
        .saturating_duration_since(fts_end)
        .saturating_sub(times.query_vector);
    let mut clock = end;
    // Lanes go back to the cache first, so the main connection of each file comes out first next time
    spare.sort_by_key(|(at, lane, _)| (Reverse(*at), Reverse(*lane)));
    let DbLists {
        notes: mut note_rows,
        sessions: mut session_rows,
        tri: mut tri_rows,
        title: mut title_rows,
        dated: mut dated_rows,
        ident: mut ident_rows,
        ident_sessions: mut ident_session_rows,
    } = found
        .into_iter()
        .fold(DbLists::default(), |mut all, lists| {
            all.add(lists);
            all
        });
    // What an eval waits past the live wait does not count against the rerank and evidence deadlines
    let started = started
        + times
            .query_vector
            .min(filters.vector_wait)
            .saturating_sub(QUERY_VECTOR_WAIT);
    // The answer has the same shape with and without vectors, so the log and `/health` say which
    if let Some(why) = &vectors_failed {
        eprintln!("search: keywords only, {why}");
    }
    // The one fact the trace, `/health` and the evals read for a search without its vector lists
    let no_vectors = match (&query_vec, vectors_skipped, asked) {
        (Some(_), _, _) if vectors_failed.is_some() => trace::SCAN_FAILED,
        (Some(_), _, _) => unscanned.unwrap_or(trace::RAN),
        (None, true, _) => trace::VECTOR_LATE,
        (None, false, true) => trace::NO_QUERY_VECTOR,
        (None, false, false) => trace::NOT_ASKED,
    };
    let keyword_only = asked && no_vectors != trace::RAN;

    if ops.checks_chunks() {
        for rows in [
            &mut note_rows,
            &mut session_rows,
            &mut tri_rows,
            &mut title_rows,
            &mut dated_rows,
            &mut ident_rows,
            &mut ident_session_rows,
            &mut knn_rows,
            &mut knn_session_rows,
        ] {
            rows.retain(|(_, cand)| ops.keeps(cand.heading.as_deref(), &cand.text));
        }
    }

    // The trace sees the vector rows a deeper scan added, the fusion only the served ones
    let served = (knn_rows.len(), knn_session_rows.len());
    knn_rows.append(&mut deeper_rows);
    knn_session_rows.append(&mut deeper_session_rows);
    trace.list("notes", 1.0, Order::LowerBetter, &note_rows);
    trace.list("sessions", 1.0, Order::LowerBetter, &session_rows);
    trace.list("trigram", 1.0, Order::LowerBetter, &tri_rows);
    trace.list("title", TITLE_WEIGHT, Order::HigherBetter, &title_rows);
    trace.list("dated", DATED_WEIGHT, Order::HigherBetter, &dated_rows);
    trace.list("ident_notes", IDENT_WEIGHT, Order::LowerBetter, &ident_rows);
    trace.list(
        "ident_sessions",
        IDENT_WEIGHT,
        Order::LowerBetter,
        &ident_session_rows,
    );
    trace.list("vector_notes", 1.0, Order::HigherBetter, &knn_rows);
    trace.list(
        "vector_sessions",
        1.0,
        Order::HigherBetter,
        &knn_session_rows,
    );
    knn_rows.truncate(served.0);
    knn_session_rows.truncate(served.1);
    if deep.is_some() {
        // Without `--depth` the trigram list runs only for a file whose notes list came short
        let full = files_with(&note_rows, depth);
        tri_rows.retain(|(_, cand)| !full.contains(&cand.db));
        for rows in [
            &mut note_rows,
            &mut session_rows,
            &mut tri_rows,
            &mut title_rows,
            &mut dated_rows,
            &mut ident_rows,
            &mut ident_session_rows,
        ] {
            first_of_each_file(rows, depth);
        }
    }

    for (_, cand) in note_rows
        .iter()
        .chain(session_rows.iter())
        .chain(tri_rows.iter())
        .chain(title_rows.iter())
        .chain(dated_rows.iter())
        .chain(ident_rows.iter())
        .chain(ident_session_rows.iter())
        .chain(knn_rows.iter())
        .chain(knn_session_rows.iter())
    {
        candidates
            .entry((cand.db, cand.chunk_id))
            .or_insert_with(|| cand.clone());
    }
    if trace.on() {
        let skips = Skips {
            tables: &tables,
            terms,
            named: &named,
            filters,
            conns: &conns,
            no_vectors,
        };
        trace_skips(&mut trace, &skips);
    }
    // Notes and sessions rank in lists of their own, so a session never pushes a note down its list
    let lists = [
        (1.0, merge_lower_better(note_rows)),
        (1.0, merge_lower_better(session_rows)),
        (1.0, merge_lower_better(tri_rows)),
        (TITLE_WEIGHT, merge_higher_better(title_rows)),
        (DATED_WEIGHT, merge_higher_better(dated_rows)),
        (IDENT_WEIGHT, merge_lower_better(ident_rows)),
        (IDENT_WEIGHT, merge_lower_better(ident_session_rows)),
        // As with the word lists, the nearest sessions never push the nearest notes down
        (1.0, merge_higher_better(knn_rows)),
        (1.0, merge_higher_better(knn_session_rows)),
    ];
    let best = fuse(&lists);

    // The link graph in memory ranks without reading every link. Before it loads, SQL reads them
    let walked = catalog::installed_at(config);
    let sources: Vec<Db> = conns.keys().copied().collect();
    let ranks = match walked {
        Some(_) => HashMap::new(),
        None => pagerank(&link_edges(&conns)?),
    };
    let max_pr = ranks
        .values()
        .copied()
        .max_by(f64::total_cmp)
        .unwrap_or(0.0);

    let now = SystemTime::now();
    let mut pooled = Vec::new();
    let mut by_db: HashMap<Db, Vec<(&Candidate, f64)>> = HashMap::new();
    for ((db, _), (score, chunk_id)) in best {
        let Some(cand) = candidates.get(&(db, chunk_id)) else {
            continue;
        };
        by_db.entry(db).or_default().push((cand, score));
    }
    for (db, items) in by_db {
        let Some(conn) = conns.get(&db) else {
            continue;
        };
        pooled.extend(load_pooled(conn, &items)?);
    }
    pooled.sort_by(final_order);

    trace.order(Stage::Fused, &pooled);
    times.fusion = lap(&mut clock);
    let budget = RERANK_ENDS.saturating_sub(spent(started));
    let reranked =
        filters.rerank && !word.is_empty() && rerank(writer, rank, &mut pooled, budget, &mut trace);
    times.rerank = lap(&mut clock);
    // The parts of the render, for the trace only
    let mut laps = Laps::of(&trace);
    let rerank_why = match (reranked, filters.rerank, word.is_empty()) {
        (true, _, _) => None,
        (false, false, _) => Some("the caller turned it off"),
        (false, true, true) => Some("the query has no words"),
        (false, true, false) => Some("under two candidates, no reranker, or no scores in time"),
    };
    let span = named_period(query, filters);
    for row in &mut pooled {
        let (pr, max_pr) = match &walked {
            Some(snapshot) => snapshot.link_rank(row.db, row.doc_id, &sources),
            None => (
                ranks.get(&(row.db, row.doc_id)).copied().unwrap_or(0.0),
                max_pr,
            ),
        };
        let before = row.score;
        let linked = pagerank_multiplier(pr, max_pr);
        row.score = boosted_score(
            row.score,
            row.project.as_deref(),
            &row.status,
            &row.path,
            row.updated.as_deref(),
            filters.boost_project.as_deref(),
            now,
        ) * linked;
        // A note dated outside the period the query names is not what it asks for
        if let Some((first, last, _)) = &span
            && let Some((from, to)) = named_span(row.path.rsplit('/').next().unwrap_or(&row.path))
            && (to < *first || from > *last)
        {
            row.score *= OUT_OF_PERIOD;
        }
        if trace.on() {
            let parts = boost_parts(row, before, linked, filters.boost_project.as_deref(), now);
            trace.boost(row.at(), parts);
        }
    }
    pooled.sort_by(final_order);
    trace.order(Stage::Boosted, &pooled);
    laps.lap("boosts");

    let vectors = chunk_vectors_for(config, &pooled);
    laps.lap("chunk_vectors");
    pooled = drop_near_duplicates(pooled, &vectors, limit, &mut trace);
    laps.lap("near_duplicates");
    fill_snippets(&mut pooled, &conns, word, tri)?;
    laps.lap("fill_snippets");
    let wanted = meaning_words(query);
    let (weights, ranked) = if filters.evidence {
        best_turns(query, &pooled)
    } else {
        (TurnWeights::default(), vec![None; pooled.len()])
    };
    laps.lap("best_turns");
    let mut hits = Vec::new();
    // Full detail asks for the turns around every hit, so it keeps them and serves no pick
    let pick = filters.evidence && filters.detailed <= DETAILED_HITS;
    let mut read: Vec<ReadSession> = Vec::new();
    for (rank, (mut row, ranked)) in pooled.into_iter().zip(ranked).enumerate() {
        let session = filters.evidence && config::is_session_archive(&row.path);
        let read_to = if pick {
            PICK_SESSIONS
        } else {
            SESSION_READ_HITS
        };
        // The session's other chunks, or none past the deadline, which leaves the turn that ranked
        let chunks = match conns.get(&row.db) {
            Some(conn)
                if session && rank < read_to && !weights.is_empty() && reads_session(started) =>
            {
                session_chunks(conn, &row, access)?
            }
            _ => Vec::new(),
        };
        laps.lap("hits.session_read");
        let gap = (!pick && rank < SECOND_TURN_HITS).then_some(if rank < filters.detailed {
            DETAILED_TURNS
        } else {
            1
        });
        let Serving { best, also, parts } = serving(&row, ranked, &chunks, &weights, gap);
        laps.lap("hits.serving");
        // A later hit whose best turn is the user's question reads one turn on, for the answer
        let asked = best
            .as_ref()
            .is_some_and(|best| best.turn.role == Some("user"));
        // The pick spends the budget on matching turns and serves none beside them
        let reach = if pick {
            0
        } else if rank < filters.detailed {
            DETAILED_TURNS
        } else {
            usize::from(asked)
        };
        // The turn that matched stands for a session hit, so an agent reads the answer, not a fragment
        let (around, chunk_id) = if let Some(best) = &best {
            row.snippet = turn_snippet(&best.text, &best.turn, query, &wanted);
            (
                best.text[best.turn.section.clone()].to_string(),
                best.chunk_id,
            )
        } else {
            let session = config::is_session_archive(&row.path);
            // A hit with no turn of its own, or one that shows only its chunk's head, shows the
            // line that matched: a chunk inside one long turn, or a note found without the word list
            if let Some(at) = best_line(&row.text, &wanted)
                && at > 0
            {
                if session && filters.evidence {
                    row.snippet = format!("…{}", chunk::take_tokens(&row.text[at..], TURN_TOKENS));
                } else if !session && row.snippet == excerpt(&row.text) {
                    row.snippet = format!("…{}", excerpt(&row.text[at..]));
                }
            }
            (row.text.clone(), row.chunk_id)
        };
        laps.lap("hits.snippet");
        let mut evidence = match conns.get(&row.db) {
            Some(conn) if session => {
                let left = EVIDENCE_ENDS.saturating_sub(spent(started));
                let around = Around {
                    text: &around,
                    chunk_id,
                    reach,
                };
                Some(evidence_for(
                    config, &conns, conn, &row, &around, access, left,
                )?)
            }
            _ => None,
        };
        laps.lap("hits.evidence");
        if rank >= filters.detailed
            && let Some(evidence) = &mut evidence
        {
            answer_only(evidence);
        }
        if let (Some(evidence), Some(best), Some(also)) = (&mut evidence, &best, also)
            && !evidence.skipped
        {
            evidence.turn = Some(best.at);
            evidence.also = Some(PlacedTurn {
                turn: also.at,
                role: also.role.map(str::to_string),
                text: turn_snippet(&also.text, &also.turn, query, &wanted),
            });
        }
        let db = row.db;
        let parent = row.parent.take();
        let line = match conns.get(&db) {
            Some(conn) if !config::is_session_archive(&row.path) => note_line(config, conn, &row)?,
            _ => None,
        };
        let mut hit = hit_from(config, row);
        hit.line = line;
        hit.parent = match (conns.get(&db), parent) {
            (Some(conn), Some(source)) => parent_of(conn, db, &source, access)?,
            _ => None,
        };
        hit.evidence = evidence;
        hit.role = best.as_ref().and_then(|best| best.role).map(str::to_string);
        if pick && session {
            read.push(ReadSession {
                hit: rank,
                db,
                chunks,
                parts,
                best,
            });
        }
        hits.push(hit);
        laps.lap("hits.build");
    }
    let mut turn_scores = None;
    let mut turns_cut = None;
    if pick {
        let ask = PickAsk {
            query,
            wanted: &wanted,
            query_vec: query_vec.as_deref(),
            paths: &opened,
        };
        let (scores, cut) = serve_pick(&mut hits, &read, &ask, &mut laps);
        turn_scores = Some(scores);
        turns_cut = Some(cut);
    }
    trace.rendered(&hits);
    hits = trim_budget(hits, TOKEN_BUDGET, &wanted, filters.detailed, &mut trace);
    hits.truncate(limit);
    laps.lap("trim_budget");
    times.render = lap(&mut clock);
    if trace::debug_level() > 0 {
        eprintln!("search {query:?}: {times}");
    }
    let slow = times.total() >= slow_after(config);
    let recorded = writer.record_search(&SearchRecord {
        times: &times,
        embed_late,
        keyword_only,
        slow,
    });
    trace.reranker(recorded.devices.rerank, rerank_why);
    let args = serde_json::to_string(filters)?;
    writer.log_query(query, &args, i64::try_from(hits.len())?)?;
    // One branch for a search that is neither traced nor slow
    let record = if trace.on() || slow {
        let after = After {
            config,
            recorded,
            terms,
            named: &named,
            filters,
            conns: &conns,
            hits: &hits,
            times: &times,
            vectors: no_vectors,
            lanes: &lanes,
            reranked,
            turn_scores,
            turns_cut,
            render: &laps.parts(),
        };
        after_search(trace, &after)
    } else {
        None
    };
    Ok(SearchResponse {
        hits,
        reranked,
        vectors: vectors_skipped.then_some("skipped".to_string()),
        trace: record,
    })
}

/// Which lists a search could not run, as the trace states them
struct Skips<'a> {
    tables: &'a Tables,
    terms: &'a Terms<'a>,
    named: &'a str,
    filters: &'a Filters,
    conns: &'a HashMap<Db, Reader>,
    no_vectors: &'static str,
}

/// Gives each list without rows its reason. The first reason a list gets stays
fn trace_skips(trace: &mut Trace, skips: &Skips<'_>) {
    const NO_NOTES: &str = "the source filter leaves no notes";
    const NO_SESSIONS: &str = "the source or type filter leaves no sessions";
    if !skips.tables.notes {
        for name in [
            "notes",
            "trigram",
            "title",
            "dated",
            "ident_notes",
            "vector_notes",
        ] {
            trace.skipped(name, NO_NOTES);
        }
    }
    if !skips.tables.sessions {
        for name in ["sessions", "ident_sessions", "vector_sessions"] {
            trace.skipped(name, NO_SESSIONS);
        }
    }
    let terms = skips.terms;
    if terms.word.is_empty() {
        for name in ["sessions", "trigram", "title", "dated"] {
            trace.skipped(name, "the query has only operators");
        }
    }
    if skips
        .conns
        .values()
        .any(|conn| split::building(conn).unwrap_or(false))
    {
        for name in ["sessions", "ident_notes", "ident_sessions"] {
            trace.skipped(name, "split building");
        }
    }
    if skips.named.is_empty() {
        trace.skipped("ident_notes", "no identifiers");
        trace.skipped("ident_sessions", "no identifiers");
    }
    if named_period(terms.raw, skips.filters).is_none() {
        trace.skipped("dated", "the query names no period");
    }
    if terms.tri.is_empty() {
        trace.skipped("trigram", "no word of three characters");
    }
    if skips.no_vectors != trace::RAN {
        trace.skipped("vector_notes", skips.no_vectors);
        trace.skipped("vector_sessions", skips.no_vectors);
    }
}

/// The time since `clock`, which moves to now
pub(super) fn lap(clock: &mut Instant) -> Duration {
    let now = Instant::now();
    let took = now - *clock;
    *clock = now;
    took
}

/// The AND query and its OR fallback for one table
#[derive(Clone, Copy)]
struct Words<'a> {
    word: &'a str,
    loose: &'a str,
}

/**
 * The words of an OR query, rarest first, for as long as their matches stay within `window`. The
 * session table ranks only the newest `window` matches, and the OR of every uncommon word in a
 * question matched 119,751 of its 196k rows, so a session older than a few weeks was never ranked,
 * even for a word only it holds. The rarest word stays even past the window
 **/
pub(super) fn rarest(
    conn: &Connection,
    table: &'static str,
    loose: &str,
    window: usize,
) -> Result<String> {
    // A query the window does not cut keeps every word
    let past = window.saturating_add(1);
    if matches_up_to(conn, table, loose, past)? <= window {
        return Ok(loose.to_string());
    }
    // A word past the window is kept only when it is the rarest of all, so its count stops there
    let mut counted = Vec::new();
    for term in loose.split(" OR ") {
        counted.push((matches_up_to(conn, table, term, past)?, term));
    }
    // Every word is past the window, so the exact counts pick the one that stays
    if counted.iter().all(|(n, _)| *n > window) {
        for (n, term) in &mut counted {
            *n = matches_up_to(conn, table, term, usize::MAX)?;
        }
    }
    counted.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    let mut total = 0usize;
    let mut kept = Vec::new();
    for (n, term) in counted {
        if !kept.is_empty() && total.saturating_add(n) > window {
            break;
        }
        total = total.saturating_add(n);
        kept.push(term);
    }
    Ok(kept.join(" OR "))
}

/// The rows of `table` that match `expr`, counted no further than `cap`, so a word in 80,000 chunks
/// costs a walk of `cap` entries when the caller only asks whether it is past a bound
pub(super) fn matches_up_to(
    conn: &Connection,
    table: &'static str,
    expr: &str,
    cap: usize,
) -> Result<usize> {
    let cap = i64::try_from(cap).unwrap_or(i64::MAX);
    let n: i64 = conn
        .prepare_cached(&format!(
            "SELECT count(*) FROM (SELECT rowid FROM {table} WHERE {table} MATCH ?1 LIMIT ?2)"
        ))?
        .query_row(rusqlite::params![expr, cap], |row| row.get(0))?;
    Ok(usize::try_from(n).unwrap_or(usize::MAX))
}

/// Ranks `table` on every word, then fills up to `depth` rows from the OR of the uncommon words, so
/// a question whose words are not all in one chunk still finds the chunks that hold most of them
#[expect(
    clippy::too_many_arguments,
    reason = "rank_chunks' arguments and the rows it appends to"
)]
fn ranked_widely(
    conn: &Connection,
    db: Db,
    table: &'static str,
    words: Words<'_>,
    filter: &RankFilter,
    depth: usize,
    newest: Option<usize>,
    rows: &mut Vec<(f64, Candidate)>,
) -> Result<()> {
    let before = rows.len();
    rows.extend(rank_chunks(
        conn, db, table, words.word, filter, depth, newest,
    )?);
    if words.loose.is_empty() || words.loose == words.word || rows.len() - before >= depth {
        return Ok(());
    }
    let seen: HashSet<i64> = rows[before..]
        .iter()
        .map(|(_, cand)| cand.chunk_id)
        .collect();
    // bm25 is lower for a better match, so the loose rows move past the worst row that held every word
    let worst = rows[before..]
        .iter()
        .map(|(score, _)| *score)
        .reduce(f64::max);
    // A window ranks only the newest matches, so the rare words alone keep the old rows in reach
    let rare = match newest {
        Some(window) => rarest(conn, table, words.loose, window)?,
        None => words.loose.to_string(),
    };
    let mut loose: Vec<(f64, Candidate)> =
        rank_chunks(conn, db, table, &rare, filter, depth, newest)?
            .into_iter()
            .filter(|(_, cand)| !seen.contains(&cand.chunk_id))
            .take(depth - (rows.len() - before))
            .collect();
    let best = loose.iter().map(|(score, _)| *score).reduce(f64::min);
    if let (Some(worst), Some(best)) = (worst, best)
        && best <= worst
    {
        let shift = worst - best + 1e-6;
        for (score, _) in &mut loose {
            *score += shift;
        }
    }
    rows.extend(loose);
    Ok(())
}
