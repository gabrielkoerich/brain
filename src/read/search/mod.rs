mod evidence;
mod get;
mod lanes;
mod period;
mod rank;
mod served;
#[cfg(test)]
mod tests;
pub mod trace;

#[cfg(test)]
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::ops::Range;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use self::evidence::SessionParts;
#[cfg(test)]
pub(crate) use self::get::BACKREFS;
pub(crate) use self::get::RELATED_DEFAULT;
pub use self::get::{
    MAX_TURNS, Part, Related, RelatedQuery, Similar, get, get_local, get_part, get_section,
    get_with, related, similar_with,
};
use self::lanes::{LaneSwitch, rarest, search_fts};
use self::period::named_period;
#[cfg(test)]
pub(crate) use self::rank::{link_edges, pagerank};
pub(crate) use self::served::{SearchHit, served_json};
use self::trace::{At, Done, Lap, ListThreads, Ran, Reading, Record, Row, Slow, Trace, TurnScores};
use crate::config::obsidian::{percent_encode, percent_encode_value};
use crate::config::{Config, SESSIONS, Scope};
use crate::store::acl::Access;
use crate::store::db::Writer;
use crate::store::errors::BadQuery;
use crate::store::filters::{DETAILED_HITS, Filters};
use crate::store::jobs::{Recorded, SearchTimes};
use crate::store::sqlite::{Db, Reader, WriterBusy, fold, open_reader};
use crate::text::operators::Parsed;
use crate::{config, store::sqlite, text::operators};

pub(crate) const RRF_K: f64 = 60.0;

const TOKEN_BUDGET: usize = 2000;

const RELATED_LIMIT: usize = 5;

/// The newest session matches one search ranks. Ranking all 90k session matches of `the` took
/// 200 ms on the bench index, where the notes table holds every match of a word in 49 ms
const SESSION_WINDOW: usize = 8192;

/// The session evidence of a search ends by this long after the search starts. A hit that has
/// not read its turns by then comes back with `skipped` set, and the rest are not read
const EVIDENCE_ENDS: Duration = Duration::from_millis(450);

/// Clip on each neighboring turn of a raw session hit, which sits outside the token budget
const TURN_TOKENS: usize = 200;

/// The first hits of a search serve a second turn of their session. They are the hits that show
/// neighbouring turns by default, where a specific query reads its answer
const SECOND_TURN_HITS: usize = DETAILED_HITS;

/// The hits that show the turns around their best turn: the first `DETAILED_HITS`, or every hit
/// when the caller asks for `full` detail, for a question whose answer needs more context. Full
/// detail serves about twice the tokens
pub fn detailed(detail: Option<&str>, limit: usize) -> Result<usize> {
    match detail {
        None | Some("brief") => Ok(DETAILED_HITS),
        Some("full") => Ok(limit),
        Some(other) => Err(BadQuery(format!("unknown detail {other}, use brief or full")).into()),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hit {
    pub id: String,
    /// The chunk the hit came from, for callers that read its full text. Not part of the API
    #[serde(skip)]
    pub chunk_id: i64,
    pub path: String,
    pub title: String,
    #[serde(rename = "type")]
    pub doc_type: String,
    pub scope: String,
    pub project: Option<String>,
    pub status: String,
    pub heading: Option<String>,
    pub snippet: String,
    pub score: f64,
    pub url: Option<String>,
    /// The day the doc was last updated, so a reader can place it in time and prefer the newer of two
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// The line of the file the hit's chunk starts at, on a note hit only
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// Set on a raw session hit only
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
    /// Who said the turn the snippet shows, for the evals that match served turns. Not part of the API
    #[serde(skip)]
    pub role: Option<String>,
    /// The session that started this one as a sub-agent, on a session hit only
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<Ref>,
    /// Sessions with this hit's title that the search folded into it as near-duplicates
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reruns: usize,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Evidence {
    /// The turn before the first turn the hit touches
    pub before: Option<SessionTurn>,
    /// The turn after the last turn the hit touches
    pub after: Option<SessionTurn>,
    /// The turns before `before`, oldest first, on the first hits of a search only
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier: Vec<SessionTurn>,
    /// The turns after `after`, on the first hits of a search only
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub later: Vec<SessionTurn>,
    /// Notes whose `source` names this session
    pub distilled: Vec<Ref>,
    /// The search ran out of time before it read this session, so the other fields are empty
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skipped: bool,
    /// Where the snippet's turn sits in the session, set beside `also` to order the two
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<usize>,
    /// A second turn of the session that matches the query, away from the turns shown around the
    /// snippet, on the first hits of a search only
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub also: Option<PlacedTurn>,
    /// The further turns of the session in session order, when the hit serves more than one. The
    /// `search` tool serves them as a list in `also`
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also_list: Vec<PlacedTurn>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTurn {
    pub role: String,
    pub text: String,
}

/// A turn with its position among the turns read of its session, counted from 1. The count is
/// the session's own when the session has at most `SESSION_READ_CHUNKS` chunks
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacedTurn {
    pub turn: usize,
    /// None for the tail of a turn whose heading was not read
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub hits: Vec<Hit>,
    pub reranked: bool,
    /// `skipped` when the query vector did not come in time and the search ran on keywords only
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vectors: Option<String>,
    /// What the search did, when the caller asked for it and may see it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace: Option<Box<Record>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ref {
    pub id: String,
    pub path: String,
    pub title: String,
    /// `embed` for a backlink from a note that shows this one inside it
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Note {
    pub id: String,
    pub path: String,
    pub title: String,
    #[serde(rename = "type")]
    pub doc_type: String,
    pub scope: String,
    pub project: Option<String>,
    pub status: String,
    pub rev: i64,
    pub created: Option<String>,
    pub updated: Option<String>,
    pub url: Option<String>,
    pub links: Vec<Ref>,
    pub broken: Vec<String>,
    pub backlinks: Vec<Ref>,
    pub body: String,
    /// The section `body` holds, when the caller asked for one
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    /// The lines of the file `body` holds, such as 3-5, when the caller asked for a line range
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<String>,
    /// The turns of the session `body` holds, such as 2-3, when the caller asked for a turn range
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turns: Option<String>,
    /// How many lines or turns the whole doc has, beside `lines` or `turns`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    /// The wikilink to paste to link here, `[[path#section]]`
    #[serde(default)]
    pub cite: String,
}

#[derive(Clone)]
struct Candidate {
    db: Db,
    doc_id: i64,
    chunk_id: i64,
    heading: Option<String>,
    snippet: String,
    /// The full-text table whose `snippet()` fills `snippet` for the final hits, none when it is set
    snippet_table: Option<&'static str>,
    text: String,
}

impl Row for Candidate {
    fn at(&self) -> At {
        At {
            db: self.db,
            doc: self.doc_id,
            chunk: self.chunk_id,
        }
    }
}

impl Row for Pooled {
    fn at(&self) -> At {
        At {
            db: self.db,
            doc: self.doc_id,
            chunk: self.chunk_id,
        }
    }

    fn score(&self) -> f64 {
        self.score
    }
}

struct Pooled {
    db: Db,
    doc_id: i64,
    chunk_id: i64,
    score: f64,
    path: String,
    title: String,
    doc_type: String,
    scope: String,
    project: Option<String>,
    status: String,
    heading: Option<String>,
    snippet: String,
    snippet_table: Option<&'static str>,
    text: String,
    updated: Option<String>,
    /// The `source` a sub-agent session's frontmatter names as its parent
    parent: Option<String>,
    /// Same-title sessions dropped as near-duplicates of this row
    reruns: usize,
}

pub(crate) type Node = (Db, i64);

pub fn search(config: &Config, query: &str, filters: &Filters) -> Result<SearchResponse> {
    let writer = local_writer(config)?;
    search_with(config, &writer, query, filters, &Access::all())
}

/**
 * The configured session agents this query leaves out: each one with `search` off, unless the
 * query names it with `[agent:<name>]` or with a `path:` inside its folder. A name in a negated
 * operator also counts as named, and the operator itself then keeps its docs out
 **/
pub(crate) fn hidden_agents(config: &Config, query: &str) -> Vec<String> {
    let query = query.to_lowercase();
    config
        .hidden_agents()
        .into_iter()
        .filter(|name| {
            !query.contains(&format!("[agent:{name}]"))
                && !query.contains(&format!("path:{SESSIONS}/{name}"))
        })
        .collect()
}

pub fn search_with(
    config: &Config,
    writer: &Writer,
    query: &str,
    filters: &Filters,
    access: &Access,
) -> Result<SearchResponse> {
    let ops = operators::parse(query);
    // Time words name the period of the dated list, so the word lists search only the other words
    let text = match named_period(query, filters) {
        Some((_, _, rest)) if ops.is_plain() && !operators::parse(&rest).fts(1).is_empty() => rest,
        _ => query.to_string(),
    };
    let text_ops = operators::parse(&text);
    let word = text_ops.fts(1);
    if word.is_empty() && !ops.narrows() {
        return Err(BadQuery("query has no searchable term".into()).into());
    }
    // The trigram index cannot match anything shorter than one trigram
    let tri = text_ops.fts(3);
    let rank = if ops.is_plain() {
        query.to_string()
    } else {
        ops.plain()
    };
    let filters = Filters {
        ops: ops.doc_filter(),
        hide_agents: hidden_agents(config, query),
        ..filters.clone()
    };
    let loose = if ops.is_plain() {
        loose_words(&text)
    } else {
        String::new()
    };
    let word = required_words(word, &loose);
    let terms = Terms {
        raw: query,
        rank: &rank,
        word: &word,
        loose: &loose,
        tri: &tri,
        ops: &ops,
    };
    search_fts(config, writer, &terms, &filters, access)
}

/// The words the first full-text pass requires: the uncommon ones of a plain query, since a
/// question's stopwords are in few of the chunks that answer it. `loose` is empty for any other
/// query, and for a plain one that holds only stopwords
fn required_words(word: String, loose: &str) -> String {
    if loose.is_empty() {
        word
    } else {
        loose.replace(" OR ", " ")
    }
}

/// True for a word that names one exact thing: a path, a constant, a version, an issue number or a
/// type. A year is a date, and a plain, capitalised or all-caps word is too common to name one thing
fn is_identifier(word: &str) -> bool {
    let chars: Vec<char> = word.chars().collect();
    if chars.len() < 3 {
        return false;
    }
    let letters = chars.iter().any(|c| c.is_alphabetic());
    let digits = chars.iter().any(char::is_ascii_digit);
    if !letters {
        let number: String = chars.iter().filter(|c| c.is_ascii_digit()).collect();
        let year = number.len() == 4 && (number.starts_with("19") || number.starts_with("20"));
        return number.len() >= 3 && number.len() == chars.len() && !year;
    }
    let inner = |mark: char| {
        chars
            .windows(3)
            .any(|w| w[1] == mark && w[0].is_alphanumeric() && w[2].is_alphanumeric())
    };
    let camel = chars
        .windows(2)
        .any(|w| w[0].is_lowercase() && w[1].is_uppercase());
    inner('/')
        || inner('_')
        || (inner('.') && chars.len() >= 5)
        || camel
        || (digits && chars.len() >= 4)
}

/// A full-text query for the chunks that hold every identifier the query names, each as a phrase
/// of the words the index holds for it, ranked by the query's words. Empty when the query names
/// none. The identifier alone ranks badly: every session about a file names it
fn identifiers(query: &str, loose: &str) -> String {
    let mut seen: Vec<String> = Vec::new();
    for word in identifier_words(query) {
        let phrase = phrase_form(word).trim().to_string();
        if !phrase.is_empty() && !seen.contains(&phrase) {
            seen.push(phrase);
        }
    }
    let named = seen
        .iter()
        .map(|phrase| format!("\"{phrase}\""))
        .collect::<Vec<_>>()
        .join(" AND ");
    if named.is_empty() || loose.is_empty() {
        named
    } else {
        format!("({named}) AND ({loose})")
    }
}

/// What one search looks for. `raw` is the query as typed, `rank` the words that embed and rerank
struct Terms<'a> {
    raw: &'a str,
    rank: &'a str,
    word: &'a str,
    /// The uncommon words of a plain query joined with OR, tried when all the words together find too few
    loose: &'a str,
    tri: &'a str,
    ops: &'a Parsed,
}

/// The lane switch and the meaning words from which `Auto` runs lanes
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LaneSetting {
    switch: LaneSwitch,
    words: usize,
}

/// How long a search may take before it is logged as slow
fn slow_after(config: &Config) -> Duration {
    Duration::from_millis(config.search.slow_ms)
}

/// What a traced or slow search hands on once its last stage is timed
struct After<'a> {
    config: &'a Config,
    /// What the registry handed back when it counted the search
    recorded: Recorded,
    terms: &'a Terms<'a>,
    named: &'a str,
    filters: &'a Filters,
    conns: &'a HashMap<Db, Reader>,
    hits: &'a [Hit],
    times: &'a SearchTimes,
    vectors: &'static str,
    lanes: &'a ListThreads,
    reranked: bool,
    turn_scores: Option<TurnScores>,
    turns_cut: Option<usize>,
    /// The parts of the render, empty when the trace is off
    render: &'a [Lap],
}

/**
 * Writes the slow-search warning and the trace, and returns the trace when the caller asked for
 * it. This runs after the stage timer stopped, so the paths it reads and the lines it formats are
 * in no stage time. `trace_us` holds what it took, for a caller that times the whole search
 **/
fn after_search(trace: Trace, after: &After<'_>) -> Option<Box<Record>> {
    let started = Instant::now();
    let terms = after.terms;
    let mut read = Reading {
        plain: terms.ops.is_plain(),
        required: terms.word.to_string(),
        loose: terms.loose.to_string(),
        rarest: String::new(),
        identifiers: after.named.to_string(),
        trigram: terms.tri.to_string(),
        period: named_period(terms.raw, after.filters).map(|(first, last, _)| (first, last)),
    };
    let done = |read: Reading| Done {
        query: terms.raw,
        read,
        filters: after.filters,
        vectors: after.vectors,
        lanes: after.lanes,
        hits: after.hits,
        times: after.times,
    };
    let log = after.recorded.log.as_ref();
    if after.times.total() >= slow_after(after.config) {
        let ran = Ran {
            devices: after.recorded.devices.clone(),
            reranked: after.reranked,
        };
        let slow = Slow::new(&trace, &done(read.clone()), ran);
        eprintln!("{}", slow.warn_line());
        if let Some(log) = &log {
            log.send(slow.json_line());
        }
    }
    if !trace.on() {
        return None;
    }
    if tables_for(after.filters).sessions && !terms.loose.is_empty() {
        let kept: Vec<String> = after
            .conns
            .values()
            .filter_map(|conn| rarest(conn, "session_fts", terms.loose, SESSION_WINDOW).ok())
            .filter(|kept| kept != terms.loose)
            .collect();
        read.rarest = kept.join(" | ");
    }
    let paths = doc_paths(after.conns, &trace.docs());
    let mut record = trace.finish(done(read), &paths)?;
    record.turn_scores = after.turn_scores;
    record.turns_cut = after.turns_cut;
    record.render = after.render.to_vec();
    record.trace_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    if trace::debug_level() >= 2 {
        eprintln!("{}", trace::trace_line(&record));
        if let Some(log) = &log {
            log.send(trace::json_line(&record));
        }
    }
    after.filters.debug.rows.map(|_| Box::new(record))
}

/// The path of each doc, read from the connections the search already holds
fn doc_paths(conns: &HashMap<Db, Reader>, docs: &[(Db, i64)]) -> HashMap<(Db, i64), String> {
    let mut out = HashMap::new();
    for (db, conn) in conns {
        let ids: Vec<i64> = docs
            .iter()
            .filter(|(of, _)| of == db)
            .map(|(_, id)| *id)
            .collect();
        let Ok(json) = serde_json::to_string(&ids) else {
            continue;
        };
        let Ok(mut stmt) = conn.prepare_cached(
            "SELECT id, path FROM docs WHERE id IN (SELECT value FROM json_each(?))",
        ) else {
            continue;
        };
        let Ok(rows) = stmt.query_map([json], |row| Ok((row.get::<_, i64>(0)?, row.get(1)?)))
        else {
            continue;
        };
        for (id, path) in rows.flatten() {
            out.insert((*db, id), path);
        }
    }
    out
}

/// Turns user text into an FTS5 MATCH expression. Splitting on everything but letters, digits and
/// `_` is what keeps the result safe to quote: no token can hold the `"` that ends a phrase
/// Words too common to rank on, in English and Portuguese, left out of the OR query. Each is
/// compared with a folded word, so "não" is here as "nao" and "esta" also stands for "está"
const COMMON: &[&str] = &[
    "a", "about", "after", "all", "an", "and", "any", "are", "as", "at", "be", "been", "but", "by",
    "can", "could", "did", "do", "does", "for", "from", "had", "has", "have", "he", "her", "his",
    "how", "i", "if", "in", "into", "is", "it", "its", "me", "might", "my", "of", "on", "or",
    "our", "she", "so", "some", "than", "that", "the", "their", "them", "then", "there", "they",
    "this", "to", "was", "we", "were", "what", "when", "where", "which", "who", "why", "will",
    "with", "would", "you", "your", "o", "os", "as", "um", "uma", "de", "da", "do", "das", "dos",
    "e", "em", "no", "na", "nos", "nas", "que", "se", "por", "para", "com", "como", "mais", "foi",
    "ser", "ao", "ou", "qual", "quando", "onde", "quem", "porque", "isso", "este", "esta",
];

/// The Portuguese stopwords `COMMON` lacked, folded. Apart, because the title list measures how
/// much of a name the query covers with the words `COMMON` alone leaves in the name
const COMMON_PT: &[&str] = &[
    "sobre", "nao", "tambem", "ja", "sao", "pelo", "pela", "pelos", "pelas", "num", "numa", "isto",
    "aquilo", "quais", "muito", "seu", "sua", "seus", "suas", "meu", "minha", "ter", "tem", "ha",
    "mas", "ele", "ela",
];

/// True for a folded word too common to rank on
fn is_common(word: &str) -> bool {
    COMMON.contains(&word) || COMMON_PT.contains(&word)
}

/// Each uncommon word of `query` once, quoted and joined with OR. Empty when it holds none. One
/// word alone is also what the first pass requires, so `ranked_widely` skips the OR pass for it
fn loose_words(query: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    for token in query.split(|c: char| !c.is_alphanumeric() && c != '_') {
        let lower = token.to_lowercase();
        if lower.chars().count() < 2 || is_common(&fold(&lower)) || words.contains(&lower) {
            continue;
        }
        words.push(lower);
    }
    words
        .iter()
        .map(|word| format!("\"{word}\""))
        .collect::<Vec<_>>()
        .join(" OR ")
}

fn validate(config: &Config, filters: &Filters) -> Result<()> {
    if let Some(scope) = &filters.scope
        && Scope::parse_name(scope).is_none()
    {
        return Err(BadQuery(format!("unknown scope {scope}")).into());
    }

    if let Some(source) = &filters.source
        && config.source_named(source).is_none()
    {
        return Err(BadQuery(format!("unknown source {source}")).into());
    }

    Ok(())
}

fn dbs_for(scope: Option<&str>, access: &Access) -> Vec<Db> {
    let mut dbs = match scope.and_then(Scope::parse_name) {
        Some(Scope::Personal | Scope::Finance) => vec![Db::Personal],
        Some(Scope::Global | Scope::Project) => vec![Db::Index],
        None => vec![Db::Index, Db::Personal],
    };
    dbs.retain(|db| opens(access, *db));
    dbs
}

fn opens(access: &Access, db: Db) -> bool {
    match db {
        Db::Index => access.opens_index(),
        Db::Personal => access.opens_personal(),
    }
}

fn open_db(config: &Config, access: &Access, db: Db) -> Result<Option<Connection>> {
    if !opens(access, db) {
        return Ok(None);
    }
    Ok(Some(open_reader(&db_path(config, db))?))
}

fn db_path(config: &Config, db: Db) -> PathBuf {
    match db {
        Db::Index => config.index_db(),
        Db::Personal => config.personal_db(),
    }
}

/// The full-text tables a search reads. A source or type filter that only one table holds skips the other
struct Tables {
    notes: bool,
    sessions: bool,
}

fn tables_for(filters: &Filters) -> Tables {
    let source = filters.source.as_deref();
    // Only raw sessions live under `sessions/`, and the session writer gives them all type `session`
    Tables {
        notes: source != Some(SESSIONS),
        sessions: source.is_none_or(|source| source == SESSIONS)
            && filters
                .doc_type
                .as_deref()
                .is_none_or(|kind| kind == "session"),
    }
}

/// The filter of a ranking query. A caller with narrow grants skips the overfetch, since few of the best ids would pass
struct RankFilter {
    sql: (String, Vec<String>),
    narrow: bool,
}

fn spent(started: Instant) -> Duration {
    #[cfg(test)]
    return started.elapsed() + SPENT.with(Cell::get);
    #[cfg(not(test))]
    started.elapsed()
}

#[cfg(test)]
thread_local! {
    /// Time a test adds to what a search has spent, so the rerank deadline is near without a wait
    static SPENT: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

impl Hit {
    /// The heading an agent is shown. None when it is the title again, and none for a raw session,
    /// whose heading is its title and the turn its chunk starts in, not the turn the snippet shows
    pub(crate) fn shown_heading(&self) -> Option<&str> {
        let heading = self.heading.as_deref()?;
        let repeats = heading
            .strip_prefix(self.title.as_str())
            .is_some_and(|rest| {
                rest.is_empty()
                    || (config::is_session_archive(&self.path) && rest.starts_with(" / "))
            });
        (!repeats).then_some(heading)
    }

    /// The turns an agent reads in the hit, in the order it reads them, each with its speaker
    /// when one is known: the snippet, the second turn and the turns around the snippet
    pub(crate) fn served_turns(&self) -> Vec<(Option<&str>, &str)> {
        let mut turns = vec![(self.role.as_deref(), self.snippet.as_str())];
        if let Some(evidence) = &self.evidence {
            for also in evidence.also.iter().chain(&evidence.also_list) {
                turns.push((also.role.as_deref(), also.text.as_str()));
            }
            let around = evidence
                .earlier
                .iter()
                .chain(&evidence.before)
                .chain(&evidence.after)
                .chain(&evidence.later);
            turns.extend(around.map(|turn| (Some(turn.role.as_str()), turn.text.as_str())));
        }
        turns
    }
}

/// The text the neighbouring turns are read around, the hit's best turn or its whole chunk
struct Around<'a> {
    text: &'a str,
    /// The chunk that holds `text`, which is not the hit's when another chunk held the best turn
    chunk_id: i64,
    /// The turns to read on each side
    reach: usize,
}

/// The folded words of `text` outside `COMMON`, with a plural cut to its singular
fn meaning_words(text: &str) -> HashSet<String> {
    fold(text)
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter_map(|word| {
            if word.chars().count() < 2 || is_common(word) {
                return None;
            }
            Some(match word.strip_suffix('s') {
                Some(stem) if stem.chars().count() > 2 => stem.to_string(),
                _ => word.to_string(),
            })
        })
        .collect()
}

/// One turn of a session chunk, as byte ranges of the chunk's text
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChunkTurn {
    /// `user` or `assistant`, and none for the tail of a turn that began in the chunk before
    role: Option<&'static str>,
    /// The whole turn with its heading, which finds it in the archive
    section: Range<usize>,
    /// What the speaker said, the text before the first tool or thinking section
    prose: Range<usize>,
    /// The tool and thinking sections, to the end of the turn
    nested: Range<usize>,
}

/// `text` as the lowercase words of letters and digits the index holds for it, with a space at
/// each end so `contains` on two of these matches whole words
fn phrase_form(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .to_lowercase();
    format!(
        " {} ",
        flat.split_whitespace().collect::<Vec<_>>().join(" ")
    )
}

/// The words of `query` that name one exact thing, see `is_identifier`
fn identifier_words(query: &str) -> Vec<&str> {
    query
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|word| is_identifier(word))
        .collect()
}

/// One chunk of a session, read to choose the turns its hit serves
struct SessionChunk {
    id: i64,
    heading: Option<String>,
    text: String,
    /// Where the chunk starts in the archive, which orders its turns among the other chunks'
    start: i64,
}

/// A turn a session hit serves, inside the chunk that holds it
struct Picked {
    chunk_id: i64,
    /// The chunk's text, which the ranges of `turn` index
    text: String,
    turn: ChunkTurn,
    /// The speaker, which for the tail of a turn is the one its heading names in the chunk before
    role: Option<&'static str>,
    /// The turn's position among the turns read of the session, from 1
    at: usize,
}

/// The turns a session hit serves: its best turn and, on the first hits, a second one
struct Serving {
    best: Option<Picked>,
    also: Option<Picked>,
    /// The scored turns of the session it chose from, which the pick chooses from again
    parts: SessionParts,
}

/// A session hit as the render loop read it, for the turn pick
struct ReadSession {
    /// The hit's rank, from 0
    hit: usize,
    db: Db,
    chunks: Vec<SessionChunk>,
    /// The scored turns of `chunks`, as its hit's serving found them
    parts: SessionParts,
    best: Option<Picked>,
}

/// What the turn pick needs of its search
struct PickAsk<'a> {
    query: &'a str,
    wanted: &'a HashSet<String>,
    /// The query's vector, none for a search on keywords only
    query_vec: Option<&'a [i8]>,
    /// The file of each database the search read, whose vectors score the turns
    paths: &'a [(Db, PathBuf)],
}

fn doc_ref_id(db: Db, doc_id: i64) -> String {
    format!("{}:{doc_id}", db.as_str())
}

fn parse_id(id: &str) -> Result<(Db, i64)> {
    let (db, number) = match id.split_once(':') {
        Some((name, number)) => (
            Db::parse_name(name).ok_or_else(|| BadQuery(format!("unknown index in {id}")))?,
            number,
        ),
        None => (Db::Index, id),
    };
    let doc_id = number
        .parse()
        .map_err(|_| BadQuery(format!("{id} is not a doc id")))?;
    Ok((db, doc_id))
}

fn url_for(config: &Config, path: &str) -> Option<String> {
    let (name, rel) = path.split_once('/')?;
    let template = config.source_named(name)?.url_template?;
    Some(
        template
            .replace("{url_value}", &percent_encode_value(rel))
            .replace("{url_path}", &percent_encode(rel))
            .replace("{path}", rel),
    )
}

fn read_body(config: &Config, path: &str) -> Result<String> {
    let file = session_file(config, path)?;
    fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))
}

fn session_file(config: &Config, path: &str) -> Result<PathBuf> {
    let (name, rel) = path.split_once('/').context("doc path has no source")?;
    let source = config
        .source_named(name)
        .with_context(|| format!("unknown source {name}"))?;
    Ok(source.path.join(rel))
}

/// A search that only opens readers, so it runs beside a server and never logs the query
pub fn search_reader(config: &Config, query: &str, filters: &Filters) -> Result<SearchResponse> {
    sqlite::reader(&config.index_db())?;
    sqlite::reader(&config.personal_db())?;
    search_with(
        config,
        &Writer::reader_only(),
        query,
        filters,
        &Access::all(),
    )
}

// The writer creates missing files, and a missing index must stay an error
fn local_writer(config: &Config) -> Result<Writer> {
    sqlite::reader(&config.index_db())?;
    sqlite::reader(&config.personal_db())?;
    match Writer::open(config) {
        // A server owns the writer, so this read goes on with readers alone
        Err(err) if err.downcast_ref::<WriterBusy>().is_some() => Ok(Writer::reader_only()),
        result => result,
    }
}
