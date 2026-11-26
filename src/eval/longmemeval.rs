//! `LongMemEval-S` (xiaowu0162/LongMemEval) as agent sessions, for `brain eval longmemeval`. The dataset
//! is never committed: the eval reads a copy the caller downloaded and checks its hash

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::locomo::{HitText, TOP_K, WARM, squash};
use crate::config::{self, Config};
use crate::eval::debug::{Header, Log, QuestionLine, Wanted};
use crate::eval::hash;
use crate::eval::index::{
    self, Key, LONGMEMEVAL_DOCUMENTS, Options, Source, Used, wait_for_vectors,
};
use crate::eval::preflight::Seen;
use crate::eval::protocol::{LONGMEMEVAL_SHA256, LONGMEMEVAL_TITLE};
use crate::read::search::{Hit, search_with, served_json};
use crate::store::acl::Access;
use crate::store::db::Writer;
use crate::store::filters::Filters;
use crate::store::sqlite;
use crate::text::fsio::atomic_write;
use crate::vault::session::{self, Session, Turn};
use crate::{clock, text::redact, upkeep::ingest};

pub const URL: &str =
    "https://huggingface.co/datasets/xiaowu0162/longmemeval/resolve/main/longmemeval_s";
/// The agent the sessions are filed under in `raw/`
pub const AGENT: &str = "longmemeval";

/// The question types in the order of their `category` number in the report
const KINDS: [&str; 6] = [
    "single-session-user",
    "single-session-assistant",
    "single-session-preference",
    "multi-session",
    "temporal-reasoning",
    "knowledge-update",
];

pub struct Question {
    pub id: String,
    pub kind: String,
    pub question: String,
    pub answer: Option<String>,
    /// As the dataset writes it, such as `2023/05/30 (Tue) 23:40`
    pub date: String,
    pub sessions: Vec<Day>,
    pub answer_sessions: Vec<String>,
}

/// One session of a question's haystack
pub struct Day {
    pub id: String,
    /// As the dataset writes it, such as `2023/05/20 (Sat) 02:21`
    pub date: String,
    pub started: Option<String>,
    pub turns: Vec<Turn>,
    /// The indexes in `turns` of the turns the dataset marks `has_answer`
    pub answers: Vec<usize>,
}

impl Question {
    /// Ids ending in `_abs` have no answer in the haystack, so recall does not apply to them
    pub fn abstention(&self) -> bool {
        self.id.ends_with("_abs")
    }

    /// The `category` number of the report, from 1, in the order of `KINDS`
    pub fn category(&self) -> u8 {
        KINDS
            .iter()
            .zip(1..)
            .find_map(|(kind, number)| (*kind == self.kind).then_some(number))
            .unwrap_or(0)
    }
}

#[derive(Deserialize)]
struct RawQuestion {
    question_id: String,
    question_type: String,
    question: String,
    #[serde(default)]
    answer: Option<Value>,
    #[serde(default)]
    question_date: String,
    haystack_session_ids: Vec<String>,
    #[serde(default)]
    haystack_dates: Vec<String>,
    haystack_sessions: Vec<Vec<RawTurn>>,
    #[serde(default)]
    answer_session_ids: Vec<String>,
}

#[derive(Deserialize)]
struct RawTurn {
    role: String,
    content: String,
    /// `true` on a turn that holds the answer. Any other value, or none, is a turn that does not
    #[serde(default)]
    has_answer: Value,
}

/// Reads the dataset and refuses any file but the one `LONGMEMEVAL_SHA256` names, so every run scores the same questions
pub fn load(path: &Path) -> Result<Vec<Question>> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let hash = format!("{:x}", Sha256::digest(&bytes));
    if hash != LONGMEMEVAL_SHA256 {
        bail!(
            "{} has sha256 {hash}, not LongMemEval-S's {LONGMEMEVAL_SHA256}. Download it from {URL}",
            path.display()
        );
    }
    parse(&bytes)
}

pub fn parse(bytes: &[u8]) -> Result<Vec<Question>> {
    let raw: Vec<RawQuestion> = serde_json::from_slice(bytes).context("parse LongMemEval")?;
    raw.into_iter().map(question).collect()
}

fn question(raw: RawQuestion) -> Result<Question> {
    if !KINDS.contains(&raw.question_type.as_str()) {
        bail!(
            "{} has the unknown type {}",
            raw.question_id,
            raw.question_type
        );
    }
    if raw.haystack_session_ids.len() != raw.haystack_sessions.len()
        || raw.haystack_dates.len() != raw.haystack_sessions.len()
    {
        bail!(
            "{} has haystack lists of different lengths",
            raw.question_id
        );
    }
    let sessions = raw
        .haystack_session_ids
        .into_iter()
        .zip(raw.haystack_dates)
        .zip(raw.haystack_sessions)
        .map(|((id, date), turns)| Day {
            id,
            started: timestamp(&date),
            date,
            answers: turns
                .iter()
                .enumerate()
                .filter(|(_, turn)| turn.has_answer == Value::Bool(true))
                .map(|(index, _)| index)
                .collect(),
            turns: turns
                .into_iter()
                .map(|turn| {
                    if turn.role == "user" {
                        Turn::User(turn.content)
                    } else {
                        Turn::Assistant(turn.content)
                    }
                })
                .collect(),
        })
        .collect();
    Ok(Question {
        id: raw.question_id,
        kind: raw.question_type,
        question: raw.question,
        answer: raw.answer.and_then(|answer| match answer {
            Value::String(text) => Some(text),
            Value::Null => None,
            other => Some(other.to_string()),
        }),
        date: raw.question_date,
        sessions,
        answer_sessions: raw.answer_session_ids,
    })
}

/// `2023/05/20 (Sat) 02:21` as `2023-05-20T02:21:00Z`, the format of a session's `started`
fn timestamp(date: &str) -> Option<String> {
    let mut parts = date.split_whitespace();
    let day = parts.next()?;
    let time = parts.next_back()?;
    let mut day = day.split('/');
    let (year, month, date): (u32, u32, u32) = (
        day.next()?.parse().ok()?,
        day.next()?.parse().ok()?,
        day.next()?.parse().ok()?,
    );
    let (hour, minute) = time.split_once(':')?;
    let (hour, minute): (u32, u32) = (hour.parse().ok()?, minute.parse().ok()?);
    ((1..=12).contains(&month) && (1..=31).contains(&date) && hour < 24 && minute < 60)
        .then(|| format!("{year:04}-{month:02}-{date:02}T{hour:02}:{minute:02}:00Z"))
}

/// A question filters on its own project, so it searches only its own haystack
pub fn project(question: &str) -> String {
    format!("longmemeval-{question}")
}

/// The archive id of the haystack session at `index`, since a session id repeats in a haystack
fn archive_id(question: &str, index: usize) -> String {
    format!("{question}-{index}")
}

/// The index of the haystack session an archive path holds
fn session_index(question: &str, path: &str) -> Option<usize> {
    Path::new(path)
        .file_stem()?
        .to_str()?
        .strip_prefix(question)?
        .strip_prefix('-')?
        .parse()
        .ok()
}

/// The sessions of every question that is searched. A session id comes back with a different date
/// in each haystack, so no two questions share a session and each one is ingested once
pub fn sessions(questions: &[Question]) -> Vec<Session> {
    questions
        .iter()
        .filter(|question| !question.abstention())
        .flat_map(|question| {
            question
                .sessions
                .iter()
                .enumerate()
                .filter(|(_, day)| !day.turns.is_empty())
                .map(|(index, day)| Session {
                    agent: AGENT.to_string(),
                    id: archive_id(&question.id, index),
                    title: Some(format!("{LONGMEMEVAL_TITLE}{}", day.date)),
                    project: Some(project(&question.id)),
                    started: day.started.clone(),
                    updated: day.started.clone(),
                    turns: day.turns.clone(),
                    ..Session::default()
                })
        })
        .collect()
}

/// Characters of a turn's start a served text must hold to serve it, and a shorter turn whole.
/// Under the 40 tokens a hit served short keeps, and past the words two turns open alike with
const SERVED_CHARS: usize = 80;

/**
 * True when `served`, the turns a hit serves with their speakers, hold `turn`: one of them holds
 * its first `SERVED_CHARS` characters, or starts inside it, as a turn cut at the token cap from the
 * line that matched does. Whitespace does not count. A served turn of another speaker never holds
 * it, since an assistant that quotes the user does not serve the user's turn. A served text with
 * no speaker, a chunk with no best turn, can hold it
 **/
fn serves(role: &str, turn: &str, served: &[(Option<&str>, &str)]) -> bool {
    let turn: String = squash(turn).into_iter().collect();
    let start: String = turn.chars().take(SERVED_CHARS).collect();
    if start.is_empty() {
        return false;
    }

    served.iter().any(|(speaker, text)| {
        if speaker.is_some_and(|speaker| speaker != role) {
            return false;
        }

        let text = squash(text.trim_start().trim_start_matches('…'));
        let cut: String = text.iter().take(SERVED_CHARS).collect();
        text.iter().collect::<String>().contains(&start)
            || (text.len() >= SERVED_CHARS && turn.contains(&cut))
    })
}

/// A marked turn in the report, as the haystack index of its session and its index there, `12:3`
fn turn_id(session: usize, turn: usize) -> String {
    format!("{session}:{turn}")
}

/// The marked turns of the hit's session that the hit serves
fn served_answer_turns(question: &Question, hit: &Hit) -> Vec<String> {
    let Some(index) = session_index(&question.id, &hit.path) else {
        return Vec::new();
    };
    let Some(day) = question.sessions.get(index) else {
        return Vec::new();
    };
    let served = hit.served_turns();
    day.answers
        .iter()
        .filter(|at| match day.turns.get(**at) {
            Some(Turn::User(text)) => serves("user", text, &served),
            Some(Turn::Assistant(text)) => serves("assistant", text, &served),
            _ => false,
        })
        .map(|at| turn_id(index, *at))
        .collect()
}

/// Writes every session to `raw/longmemeval/` the way a pushed transcript lands there, and returns how many
pub fn write_archives(config: &Config, questions: &[Question]) -> Result<usize> {
    let mut written = 0;
    for session in sessions(questions) {
        let project = session.project.clone().unwrap_or_default();
        let path = session::archive_path(config, AGENT, &session.id, session.started.as_deref());
        let text = redact::redact(&session::render(&session, &project)).text;
        atomic_write(&path, text.as_bytes())?;
        written += 1;
    }
    Ok(written)
}

/// Which questions a run searches. They decide which sessions are ingested
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    All,
    /// `--limit`: the first questions of the file
    Limit(usize),
    /// `--sample`: this many questions of each type
    Sample(usize),
}

impl Selection {
    pub fn new(limit: Option<usize>, sample: Option<usize>) -> Result<Self> {
        match (limit, sample) {
            (Some(_), Some(_)) => bail!("--limit and --sample cannot be combined"),
            (Some(limit), None) => Ok(Self::Limit(limit)),
            (None, Some(per_type)) => Ok(Self::Sample(per_type)),
            (None, None) => Ok(Self::All),
        }
    }

    fn apply(self, mut questions: Vec<Question>) -> Vec<Question> {
        match self {
            Self::All => questions,
            Self::Limit(limit) => {
                questions.truncate(limit);
                questions
            }
            Self::Sample(per_type) => sample(questions, per_type),
        }
    }

    fn label(self) -> String {
        match self {
            Self::All => "all".to_string(),
            Self::Limit(limit) => format!("limit {limit}"),
            Self::Sample(per_type) => format!("sample {per_type}"),
        }
    }
}

/**
 * The first `per_type` questions of each type in the order of their id's sha256, all of a type
 * that has fewer, in the file's order. The choice is a function of the id alone, so it is the same
 * on every run and a larger sample holds a smaller one. Abstention questions stay in the list,
 * where they are counted and never searched or ingested
 **/
pub fn sample(questions: Vec<Question>, per_type: usize) -> Vec<Question> {
    let mut keyed: Vec<(String, &Question)> = questions
        .iter()
        .filter(|question| !question.abstention())
        .map(|question| (hash(&[&question.id]), question))
        .collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    let mut taken: BTreeMap<&str, usize> = BTreeMap::new();
    let chosen: BTreeSet<String> = keyed
        .into_iter()
        .filter_map(|(_, question)| {
            let count = taken.entry(question.kind.as_str()).or_default();
            *count += 1;
            (*count <= per_type).then(|| question.id.clone())
        })
        .collect();
    questions
        .into_iter()
        .filter(|question| question.abstention() || chosen.contains(&question.id))
        .collect()
}

/// What `--sample` chose, which the report and the table carry
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Sampled {
    pub per_type: usize,
    /// The questions searched
    pub questions: usize,
}

impl Sampled {
    /// The line above the table. A sample reads a trend, and its scores are not the dataset's
    fn notice(self) -> String {
        format!(
            "sample: {} per type, {} questions. A sampled run is not a number to report\n",
            self.per_type, self.questions
        )
    }
}

#[derive(Debug, Serialize)]
pub struct Answer {
    /// The question id, which the judge groups and hashes by
    pub conversation: String,
    pub question: String,
    pub answer: Option<String>,
    pub category: u8,
    pub kind: String,
    pub question_date: String,
    /// The ids of the sessions that hold the answer
    pub evidence: Vec<String>,
    /// The turns the dataset marks as holding the answer, see `turn_id`
    pub answer_turns: Vec<String>,
    /// Those of `answer_turns` the top 10 hits serve
    pub served_turns: Vec<String>,
    /// The haystack session id of each hit, in rank order
    pub found: Vec<Option<String>>,
    pub hits: Vec<HitText>,
    pub ms: f64,
    pub reranked: bool,
}

#[derive(Debug, Serialize)]
pub struct Score {
    pub kind: String,
    pub questions: usize,
    /// Share of answer sessions among the top 5 and top 10 hits
    pub recall_5: f64,
    pub recall_10: f64,
    /// `recall_all`: share of questions with every answer session in the top 5 and top 10
    pub recall_all_5: f64,
    pub recall_all_10: f64,
    /// `hit`: share of questions with any answer session in the top 5 and top 10
    pub hit_5: f64,
    pub hit_10: f64,
    /// Reciprocal rank of the first hit in an answer session
    pub mrr: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub reranked: f64,
    /// Share of the questions with a marked answer turn whose top 10 hits serve every marked turn
    pub served_all_10: f64,
    /// The same share for at least one marked turn
    pub served_any_10: f64,
    /// Questions with no marked answer turn, which the two shares leave out
    pub unmarked: usize,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub dataset: &'static str,
    pub ran_at: String,
    pub scores: Vec<Score>,
    /// Questions with no answer in their haystack, which are not searched
    pub abstention: usize,
    pub answers: Vec<Answer>,
    /// The machine's load before and after the run. A run with `loaded` set is not a number to report
    #[serde(skip_serializing_if = "Option::is_none")]
    pub load: Option<Seen>,
    /// Whether the run built its index or reused a kept one, with the key and the ingest seconds
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<Used>,
    /// Set by `--sample`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample: Option<Sampled>,
}

/// Scores each selected question on the index `--index` keeps, or on a temporary one, opened
/// through the embedding writer the server runs
pub fn run(
    data: &Path,
    out: Option<&Path>,
    selection: Selection,
    index: &Options,
    log: &mut Log,
) -> Result<Report> {
    let source = Source {
        options: index,
        writer: &Writer::open_embedding,
        vectors_within: Duration::from_hours(12),
    };
    let mut report = run_on(load(data)?, LONGMEMEVAL_SHA256, selection, &source, log)?;
    report.load = log.load_after();
    if let Some(out) = out {
        let json = serde_json::to_vec_pretty(&report).context("serialize the report")?;
        atomic_write(out, &json)?;
    }
    Ok(report)
}

/// `run` on parsed questions of the file with the sha256 `dataset`. Only the searched questions'
/// sessions are in the index, so their ids are the selection part of its key
pub fn run_on(
    questions: Vec<Question>,
    dataset: &str,
    selection: Selection,
    source: &Source<'_>,
    log: &mut Log,
) -> Result<Report> {
    let questions = selection.apply(questions);
    let ids: Vec<&str> = questions
        .iter()
        .filter(|question| !question.abstention())
        .map(|question| question.id.as_str())
        .collect();
    let key = Key::new(
        "longmemeval",
        dataset,
        index::selection(&selection.label(), &ids),
        LONGMEMEVAL_DOCUMENTS,
    );
    let opened = index::open(source, key, &|config| write_archives(config, &questions))?;
    let mut report = ask_all(
        &opened.config,
        &opened.writer,
        &questions,
        Some(&opened.used),
        log,
    )?;
    report.index = Some(opened.used);
    if let Selection::Sample(per_type) = selection {
        report.sample = Some(Sampled {
            per_type,
            questions: ids.len(),
        });
    }
    Ok(report)
}

pub fn evaluate(
    config: &Config,
    writer: &Writer,
    questions: &[Question],
    vectors_within: Duration,
    log: &mut Log,
) -> Result<Report> {
    ingest::ingest(config, writer)?;
    wait_for_vectors(config, vectors_within)?;
    ask_all(config, writer, questions, None, log)
}

/// The searches alone, on an index that holds every session and its vectors. `used` is the index
/// the debug log header names
pub fn ask_all(
    config: &Config,
    writer: &Writer,
    questions: &[Question],
    used: Option<&Used>,
    log: &mut Log,
) -> Result<Report> {
    writer.warm_rerank(WARM);
    log.header(&Header::new("longmemeval", config, writer), used)?;
    let index = sqlite::reader(&config.index_db())?;
    let mut chunk_text = index.prepare("SELECT text FROM chunks WHERE id = ?1")?;
    let mut answers = Vec::new();
    let mut abstention = 0;
    for question in questions {
        if question.abstention() {
            abstention += 1;
            continue;
        }
        let filters = Filters {
            project: Some(project(&question.id)),
            source: Some(config::SESSIONS.to_string()),
            limit: TOP_K,
            vector_wait: log.vector_wait(),
            debug: log.ask(),
            ..Filters::default()
        };
        let started = Instant::now();
        let mut found = search_with(config, writer, &question.question, &filters, &Access::all())?;
        let record = found.trace.take();
        // The trace is built after the search's last stage, so its time is not the search's
        let traced = Duration::from_micros(record.as_ref().map_or(0, |record| record.trace_us));
        let ms = started.elapsed().saturating_sub(traced).as_secs_f64() * 1000.0;
        let mut hits = Vec::new();
        let mut sessions = Vec::new();
        for hit in found.hits.into_iter().take(TOP_K) {
            let text: String = chunk_text
                .query_row([hit.chunk_id], |row| row.get(0))
                .unwrap_or_else(|_| hit.snippet.clone());
            sessions.push(
                session_index(&question.id, &hit.path)
                    .and_then(|index| question.sessions.get(index))
                    .map(|day| day.id.clone()),
            );
            hits.push(HitText {
                path: hit.path.clone(),
                title: hit.title.clone(),
                text,
                turns: Vec::new(),
                served_turns: served_answer_turns(question, &hit),
                served: served_json(hit)?,
            });
        }
        if let Some(record) = record {
            let wanted: Vec<Wanted> = question
                .answer_sessions
                .iter()
                .map(|id| Wanted {
                    id: id.clone(),
                    rank: sessions
                        .iter()
                        .position(|found| found.as_ref() == Some(id))
                        .map(|at| at + 1),
                    paths: question
                        .sessions
                        .iter()
                        .enumerate()
                        .filter(|(_, day)| day.id == *id)
                        .map(|(index, _)| format!("/{}.md", archive_id(&question.id, index)))
                        .collect(),
                })
                .collect();
            log.question(QuestionLine::new(
                &question.id,
                &question.question,
                &question.kind,
                &wanted,
                *record,
            ))?;
        }
        let answer_turns: Vec<String> = question
            .sessions
            .iter()
            .enumerate()
            .flat_map(|(index, day)| day.answers.iter().map(move |at| turn_id(index, *at)))
            .collect();
        let served_turns = answer_turns
            .iter()
            .filter(|id| hits.iter().any(|hit| hit.served_turns.contains(id)))
            .cloned()
            .collect();
        answers.push(Answer {
            conversation: question.id.clone(),
            question: question.question.clone(),
            answer: question.answer.clone(),
            category: question.category(),
            kind: question.kind.clone(),
            question_date: question.date.clone(),
            evidence: question.answer_sessions.clone(),
            answer_turns,
            served_turns,
            found: sessions,
            hits,
            ms,
            reranked: found.reranked,
        });
    }
    let mut by_kind: BTreeMap<String, Vec<&Answer>> = BTreeMap::new();
    for answer in &answers {
        by_kind
            .entry(format!("{}{}", answer.category, answer.kind))
            .or_default()
            .push(answer);
    }
    let mut scores: Vec<Score> = by_kind
        .into_values()
        .map(|answers| score(answers[0].kind.clone(), &answers))
        .collect();
    let everyone: Vec<&Answer> = answers.iter().collect();
    scores.push(score("all".to_string(), &everyone));
    Ok(Report {
        dataset: LONGMEMEVAL_SHA256,
        ran_at: clock::now_utc(),
        scores,
        abstention,
        answers,
        load: None,
        index: None,
        sample: None,
    })
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "counts of questions and sessions are far below 2^52, so they convert to f64 exactly"
)]
fn score(kind: String, answers: &[&Answer]) -> Score {
    let n = answers.len().max(1) as f64;
    let mut recall_5 = 0.0;
    let mut recall_10 = 0.0;
    let mut all_5 = 0.0;
    let mut all_10 = 0.0;
    let mut hit_5 = 0.0;
    let mut hit_10 = 0.0;
    let mut mrr = 0.0;
    let mut times = Vec::new();
    let mut reranked = 0.0;
    let mut marked = 0;
    let mut served_all = 0.0;
    let mut served_any = 0.0;
    for answer in answers {
        if !answer.answer_turns.is_empty() {
            marked += 1;
            if answer.served_turns.len() == answer.answer_turns.len() {
                served_all += 1.0;
            }
            if !answer.served_turns.is_empty() {
                served_any += 1.0;
            }
        }
        let wanted = answer.evidence.len().max(1) as f64;
        let in_top = |k: usize| {
            answer
                .evidence
                .iter()
                .filter(|id| {
                    answer
                        .found
                        .iter()
                        .take(k)
                        .any(|found| found.as_ref() == Some(id))
                })
                .count()
        };
        let (found_5, found_10) = (in_top(5), in_top(10));
        recall_5 += found_5 as f64 / wanted;
        recall_10 += found_10 as f64 / wanted;
        if !answer.evidence.is_empty() && found_5 == answer.evidence.len() {
            all_5 += 1.0;
        }
        if !answer.evidence.is_empty() && found_10 == answer.evidence.len() {
            all_10 += 1.0;
        }
        if found_5 > 0 {
            hit_5 += 1.0;
        }
        if found_10 > 0 {
            hit_10 += 1.0;
        }
        if let Some(rank) = answer.found.iter().position(|found| {
            found
                .as_ref()
                .is_some_and(|id| answer.evidence.contains(id))
        }) {
            mrr += 1.0 / (rank + 1) as f64;
        }
        times.push(answer.ms);
        if answer.reranked {
            reranked += 1.0;
        }
    }
    times.sort_by(f64::total_cmp);
    let pct = |percent: usize| {
        times
            .get(times.len().saturating_sub(1) * percent / 100)
            .copied()
            .unwrap_or(0.0)
    };
    Score {
        kind,
        questions: answers.len(),
        recall_5: recall_5 / n,
        recall_10: recall_10 / n,
        recall_all_5: all_5 / n,
        recall_all_10: all_10 / n,
        hit_5: hit_5 / n,
        hit_10: hit_10 / n,
        mrr: mrr / n,
        p50_ms: pct(50),
        p95_ms: pct(95),
        reranked: reranked / n,
        served_all_10: served_all / marked.max(1) as f64,
        served_any_10: served_any / marked.max(1) as f64,
        unmarked: answers.len() - marked,
    }
}

/// The scores as a table, one row per question type, then the abstention count
pub fn table(report: &Report) -> String {
    let mut out = String::from(
        "type                       questions  recall@5  recall@10  recall_all@5  recall_all@10  hit@5  hit@10  mrr    p50ms  p95ms  reranked  served_all@10  served_any@10\n",
    );
    for score in &report.scores {
        let _ = writeln!(
            out,
            "{:<26} {:>9}  {:>8.3}  {:>9.3}  {:>12.3}  {:>13.3}  {:>5.3}  {:>6.3}  {:.3}  {:>5.0}  {:>5.0}  {:>8.2}  {:>13.3}  {:>13.3}",
            score.kind,
            score.questions,
            score.recall_5,
            score.recall_10,
            score.recall_all_5,
            score.recall_all_10,
            score.hit_5,
            score.hit_10,
            score.mrr,
            score.p50_ms,
            score.p95_ms,
            score.reranked,
            score.served_all_10,
            score.served_any_10
        );
    }
    let unmarked = report.scores.last().map_or(0, |all| all.unmarked);
    let _ = writeln!(
        out,
        "{:<26} {unmarked:>9}  not in served_all and served_any, the dataset marks no answer turn",
        "unmarked"
    );
    let _ = writeln!(
        out,
        "{:<26} {:>9}  not searched, they have no answer session",
        "abstention", report.abstention
    );
    if let Some(sample) = report.sample {
        out.insert_str(0, &sample.notice());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ml::device::Device;
    use crate::ml::embed::{HashEmbedder, MODEL_DIM, MODEL_NAME};
    use crate::read::bench::config_at;
    use crate::text::chunk;

    /// Three questions in the dataset's shape. `q2` repeats `shared` with another date, as the real
    /// file does, and `q3` is an abstention. `q1` marks its answer turn and `q2` marks none
    const SAMPLE: &str = r#"[
        {
            "question_id": "q1", "question_type": "single-session-user",
            "question": "Which marathon did I run in Lisbon?", "answer": "The Lisbon marathon",
            "question_date": "2023/05/30 (Tue) 23:40",
            "haystack_session_ids": ["shared", "answer_q1", "empty"],
            "haystack_dates": ["2023/05/20 (Sat) 02:21", "2023/05/22 (Mon) 14:05", "2023/05/23 (Tue) 01:00"],
            "haystack_sessions": [
                [{"role": "user", "content": "How do I bake sourdough bread?", "has_answer": null}, {"role": "assistant", "content": "Mix flour, water and starter.", "has_answer": "no"}],
                [{"role": "user", "content": "I finished the Lisbon marathon in four hours.", "has_answer": true}, {"role": "assistant", "content": "Congratulations on the run.", "has_answer": false}],
                []
            ],
            "answer_session_ids": ["answer_q1"]
        },
        {
            "question_id": "q2", "question_type": "multi-session",
            "question": "How many sourdough loaves and zebra paintings did I make?", "answer": 5,
            "question_date": "2023/06/30 (Fri) 10:00",
            "haystack_session_ids": ["shared", "answer_q2_a", "answer_q2_b"],
            "haystack_dates": ["2023/06/01 (Thu) 08:00", "2023/06/02 (Fri) 09:00", "2023/06/03 (Sat) 10:00"],
            "haystack_sessions": [
                [{"role": "user", "content": "How do I bake sourdough bread?"}, {"role": "assistant", "content": "Mix flour, water and starter."}],
                [{"role": "user", "content": "I baked three sourdough loaves today."}],
                [{"role": "user", "content": "I painted two zebra paintings this week."}]
            ],
            "answer_session_ids": ["answer_q2_a", "answer_q2_b"]
        },
        {
            "question_id": "q3_abs", "question_type": "temporal-reasoning",
            "question": "When did I visit Mars?", "answer": "You never mentioned Mars.",
            "question_date": "2023/07/01 (Sat) 10:00",
            "haystack_session_ids": ["mars"], "haystack_dates": ["2023/07/01 (Sat) 09:00"],
            "haystack_sessions": [[{"role": "user", "content": "Tell me about rockets."}]],
            "answer_session_ids": ["mars"]
        }
    ]"#;

    fn writer(config: &Config) -> Writer {
        let embedder = HashEmbedder::new(MODEL_NAME, MODEL_DIM, Device::Cpu);
        Writer::spawn_configured(config, Some(Box::new(embedder)), None, None).unwrap()
    }

    #[test]
    fn parses_questions_with_their_dates_types_and_answers() {
        let questions = parse(SAMPLE.as_bytes()).unwrap();
        let [first, second, third] = &questions[..] else {
            panic!("three questions");
        };
        assert_eq!(first.category(), 1);
        assert_eq!(second.category(), 4);
        assert_eq!(second.answer.as_deref(), Some("5"));
        assert_eq!(first.sessions.len(), 3);
        assert_eq!(
            first.sessions[1].started.as_deref(),
            Some("2023-05-22T14:05:00Z")
        );
        assert_eq!(first.answer_sessions, ["answer_q1"]);
        // Only `true` marks a turn, and any other value is read as no mark
        let marked: Vec<&[usize]> = first.sessions.iter().map(|day| &day.answers[..]).collect();
        assert_eq!(marked, [&[][..], &[0], &[]]);
        assert!(second.sessions.iter().all(|day| day.answers.is_empty()));
        assert!(!first.abstention() && third.abstention());
        assert_eq!(timestamp("yesterday"), None);
        assert_eq!(timestamp("2023/13/20 (Sat) 02:21"), None);
    }

    #[test]
    fn refuses_an_unknown_type_and_lists_of_different_lengths() {
        let unknown = SAMPLE.replace("multi-session", "multi-hop");
        assert!(parse(unknown.as_bytes()).is_err());
        let short = SAMPLE.replace(
            r#""haystack_dates": ["2023/07/01 (Sat) 09:00"]"#,
            r#""haystack_dates": []"#,
        );
        assert!(parse(short.as_bytes()).is_err());
    }

    #[test]
    fn writes_each_session_once_under_its_questions_project_and_skips_empty_and_abstention() {
        let root = tempfile::tempdir().unwrap();
        let config = config_at(root.path());
        let questions = parse(SAMPLE.as_bytes()).unwrap();
        assert_eq!(write_archives(&config, &questions).unwrap(), 5);
        let may = config.raw_dir().join(AGENT).join("2023-05");
        let answer = fs::read_to_string(may.join("q1-1.md")).unwrap();
        assert!(answer.contains("project: longmemeval-q1"), "{answer}");
        assert!(
            answer.contains("Chat on 2023/05/22 (Mon) 14:05"),
            "{answer}"
        );
        assert!(
            answer.contains("## user\n\nI finished the Lisbon marathon"),
            "{answer}"
        );
        assert!(!may.join("q1-2.md").exists(), "an empty session is skipped");
        let june = config.raw_dir().join(AGENT).join("2023-06");
        assert!(june.join("q2-0.md").exists());
        assert!(
            !config.raw_dir().join(AGENT).join("2023-07").exists(),
            "an abstention question is not ingested"
        );
    }

    #[test]
    fn load_refuses_a_file_that_is_not_the_pinned_dataset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("longmemeval_s");
        fs::write(&path, SAMPLE).unwrap();
        let err = load(&path).err().expect("a different file must be refused");
        assert!(err.to_string().contains(LONGMEMEVAL_SHA256), "{err}");
    }

    #[test]
    fn evaluate_finds_the_answer_sessions_only_among_the_haystack_and_writes_a_judge_report() {
        let root = tempfile::tempdir().unwrap();
        let config = config_at(root.path());
        let questions = parse(SAMPLE.as_bytes()).unwrap();
        write_archives(&config, &questions).unwrap();
        let report = evaluate(
            &config,
            &writer(&config),
            &questions,
            Duration::from_secs(60),
            &mut Log::off(),
        )
        .unwrap();
        assert_eq!(report.abstention, 1);
        assert_eq!(report.answers.len(), 2);

        let first = &report.answers[0];
        assert_eq!(
            first.found.first(),
            Some(&Some("answer_q1".to_string())),
            "{:?}",
            first.found
        );
        assert!(
            first.hits.iter().all(|hit| hit.path.contains("/q1-")),
            "a hit from another question's haystack leaked in: {:?}",
            first.found
        );
        let second = &report.answers[1];
        assert!(second.hits.iter().all(|hit| hit.path.contains("/q2-")));
        for id in ["answer_q2_a", "answer_q2_b"] {
            assert!(
                second.found.contains(&Some(id.to_string())),
                "{:?}",
                second.found
            );
        }

        let all = report
            .scores
            .iter()
            .find(|score| score.kind == "all")
            .unwrap();
        assert_eq!(all.questions, 2);
        assert_eq!(
            (
                all.recall_5,
                all.recall_10,
                all.recall_all_5,
                all.recall_all_10,
                all.hit_5,
                all.hit_10
            ),
            (1.0, 1.0, 1.0, 1.0, 1.0, 1.0)
        );
        assert!(all.mrr > 0.5 && all.p50_ms <= all.p95_ms, "{all:?}");
        // `q1` marks one turn, which its hit serves, and `q2` marks none, so it is left out
        assert_eq!(
            (first.answer_turns.as_slice(), first.served_turns.as_slice()),
            (&["1:0".to_string()][..], &["1:0".to_string()][..])
        );
        assert_eq!(first.hits[0].served_turns, ["1:0"]);
        assert!(second.answer_turns.is_empty() && second.served_turns.is_empty());
        assert_eq!(
            (all.served_all_10, all.served_any_10, all.unmarked),
            (1.0, 1.0, 1)
        );
        let shown = table(&report);
        assert!(
            shown
                .lines()
                .next()
                .unwrap()
                .ends_with("served_all@10  served_any@10"),
            "{shown}"
        );
        assert!(
            shown.contains(" 1  not in served_all and served_any"),
            "{shown}"
        );
        let by_kind: Vec<&str> = report.scores.iter().map(|s| s.kind.as_str()).collect();
        assert_eq!(by_kind, ["single-session-user", "multi-session", "all"]);
        assert!(table(&report).contains("abstention"), "{}", table(&report));

        let json: Value = serde_json::to_value(&report).unwrap();
        let case = &json["answers"][1];
        assert_eq!(case["conversation"], "q2");
        assert_eq!(case["category"], 4);
        assert_eq!(case["answer"], "5");
        assert_eq!(
            case["evidence"],
            serde_json::json!(["answer_q2_a", "answer_q2_b"])
        );
        let hit = &case["hits"][0];
        for key in ["path", "title", "text", "turns", "served"] {
            assert!(hit.get(key).is_some(), "the hit has no {key}");
        }
        let marked = &json["answers"][0];
        assert_eq!(marked["answer_turns"], serde_json::json!(["1:0"]));
        assert_eq!(marked["served_turns"], serde_json::json!(["1:0"]));
        assert_eq!(json["scores"][0]["served_all_10"], 1.0);
    }

    #[test]
    fn a_turn_is_served_by_its_own_speaker_whole_or_cut_and_not_by_a_quote() {
        let short = "I finished the Lisbon marathon\nin  four hours.";
        let flat = "I finished the Lisbon marathon in four hours.";
        assert!(serves("user", short, &[(Some("user"), flat)]));
        assert!(serves(
            "user",
            short,
            &[(Some("assistant"), "Well done."), (Some("user"), flat)]
        ));
        // The assistant quotes the user: the words are served and the user's turn is not
        let quote = format!("You said: {flat} That is fast.");
        assert!(!serves("user", short, &[(Some("assistant"), &quote)]));
        // A chunk served with no best turn names no speaker, and it can hold the turn
        let lines = format!("…## user\n\n{flat}\n\n## assistant\n\nWell done.");
        assert!(serves("user", short, &[(None, &lines)]));
        // A short turn is matched whole
        assert!(!serves(
            "user",
            short,
            &[(
                Some("user"),
                "I finished the Lisbon marathon in five hours."
            )]
        ));
        assert!(!serves("user", "", &[(Some("user"), "")]));

        // A turn past the token cap is served by its first 200 tokens
        let long = (0..400)
            .map(|n| format!("word{n}"))
            .collect::<Vec<_>>()
            .join(" ");
        let head = chunk::take_tokens(&long, 200);
        assert!(head.len() < long.len() / 2);
        assert!(serves("assistant", &long, &[(Some("assistant"), &head)]));
        // And by a cut that starts at the line that matched, which the search marks with `…`
        let middle = format!("…{}", chunk::take_tokens(&long[long.len() / 2..], 200));
        assert!(!middle.contains("word0 "));
        assert!(serves("assistant", &long, &[(Some("assistant"), &middle)]));
        assert!(!serves("user", &long, &[(Some("assistant"), &middle)]));
        // A cut of another turn does not serve it
        let other = (0..400)
            .map(|n| format!("term{n}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(!serves("assistant", &long, &[(Some("assistant"), &other)]));
        // A cut too short to tell is not counted
        assert!(!serves(
            "assistant",
            &long,
            &[(Some("assistant"), "…word200 word201")]
        ));
    }

    #[test]
    fn served_shares_count_the_questions_with_a_marked_turn_and_leave_the_rest_out() {
        let answer = |marked: &[&str], served: &[&str]| Answer {
            conversation: "q".to_string(),
            question: "q".to_string(),
            answer: None,
            category: 4,
            kind: "multi-session".to_string(),
            question_date: String::new(),
            evidence: vec!["a".to_string()],
            answer_turns: marked.iter().map(|id| (*id).to_string()).collect(),
            served_turns: served.iter().map(|id| (*id).to_string()).collect(),
            found: vec![Some("a".to_string())],
            hits: Vec::new(),
            ms: 1.0,
            reranked: false,
        };
        let answers = [
            answer(&["0:1", "3:0"], &["0:1", "3:0"]),
            answer(&["0:1", "3:0"], &["3:0"]),
            answer(&["2:2"], &[]),
            answer(&["2:2"], &["2:2"]),
            answer(&[], &[]),
        ];
        let refs: Vec<&Answer> = answers.iter().collect();
        let scored = score("multi-session".to_string(), &refs);
        assert_eq!(
            (scored.served_all_10, scored.served_any_10, scored.unmarked),
            (0.5, 0.75, 1)
        );
        // The session columns still count every question
        assert_eq!((scored.questions, scored.recall_all_10), (5, 1.0));
        // A type with no marked turn at all shows 0 and its count
        let none = [answer(&[], &[])];
        let scored = score("multi-session".to_string(), &[&none[0]]);
        assert_eq!(
            (scored.served_all_10, scored.served_any_10, scored.unmarked),
            (0.0, 0.0, 1)
        );
    }

    #[test]
    fn a_missed_answer_session_lowers_recall_and_mrr() {
        let answer = |found: &[&str]| Answer {
            conversation: "q".to_string(),
            question: "q".to_string(),
            answer: None,
            category: 4,
            kind: "multi-session".to_string(),
            question_date: String::new(),
            evidence: vec!["a".to_string(), "b".to_string()],
            answer_turns: Vec::new(),
            served_turns: Vec::new(),
            found: found.iter().map(|id| Some((*id).to_string())).collect(),
            hits: Vec::new(),
            ms: 1.0,
            reranked: false,
        };
        let answers = [answer(&["x", "a", "y", "z", "w", "b"]), answer(&["x", "y"])];
        let refs: Vec<&Answer> = answers.iter().collect();
        let scored = score("multi-session".to_string(), &refs);
        assert_eq!(scored.recall_5, 0.25);
        assert_eq!(scored.recall_10, 0.5);
        assert_eq!((scored.recall_all_5, scored.recall_all_10), (0.0, 0.5));
        assert_eq!((scored.hit_5, scored.hit_10), (0.5, 0.5));
        assert_eq!(scored.mrr, 0.25);
    }
}
