//! `LoCoMo` (snap-research/locomo, CC BY-NC 4.0) as agent sessions, for `brain eval locomo`. The dataset is
//! never committed: the eval reads a copy the caller downloaded and checks its hash

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::config::{self, Config};
use crate::eval::debug::{Header, Log, QuestionLine, Wanted};
use crate::eval::index::{self, Key, LOCOMO_DOCUMENTS, Options, Source, Used, wait_for_vectors};
use crate::eval::judge::{Changes, Grade, Part};
use crate::eval::preflight::Seen;
use crate::eval::protocol::LOCOMO_SHA256;
use crate::read::search::{Hit, get_with, search_with, served_json};
use crate::store::acl::Access;
use crate::store::db::Writer;
use crate::store::filters::Filters;
use crate::store::sqlite;
use crate::text::fsio::atomic_write;
use crate::vault::session::{self, Session, Turn};
use crate::{clock, text::redact, upkeep::ingest};

pub const URL: &str =
    "https://raw.githubusercontent.com/snap-research/locomo/main/data/locomo10.json";
/// The agent the sessions are filed under in `raw/`
pub const AGENT: &str = "locomo";

const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];

pub struct Conversation {
    pub id: String,
    /// The first speaker's lines become user turns, the second's assistant turns
    pub speakers: [String; 2],
    pub days: Vec<Day>,
    pub questions: Vec<Question>,
}

/// One `LoCoMo` session, a dated stretch of the conversation
pub struct Day {
    pub number: u32,
    /// As the dataset writes it, such as `1:56 pm on 8 May, 2023`
    pub date: String,
    pub started: Option<String>,
    pub lines: Vec<Line>,
}

pub struct Line {
    pub speaker: String,
    pub dia_id: String,
    pub text: String,
    pub caption: Option<String>,
}

pub struct Question {
    pub question: String,
    pub answer: Option<String>,
    /// Turn ids such as `D1:3`, the malformed ones dropped
    pub evidence: Vec<String>,
    pub category: u8,
}

impl Question {
    /// Categories 1 to 4 with evidence, since category 5 is adversarial and has no answer
    pub fn answerable(&self) -> bool {
        (1..=4).contains(&self.category) && !self.evidence.is_empty()
    }
}

impl Line {
    /// The speaker and turn id lead the line, so a hit shows which turn it holds
    pub fn render(&self) -> String {
        let mut out = format!("{} ({}): {}", self.speaker, self.dia_id, self.text);
        if let Some(caption) = &self.caption {
            let _ = write!(out, " [shares a photo: {caption}]");
        }
        out
    }
}

#[derive(Deserialize)]
struct RawSample {
    sample_id: String,
    conversation: Map<String, Value>,
    #[serde(default)]
    qa: Vec<RawQa>,
}

#[derive(Deserialize)]
struct RawQa {
    question: String,
    #[serde(default)]
    answer: Option<Value>,
    #[serde(default)]
    evidence: Vec<String>,
    category: u8,
}

#[derive(Deserialize)]
struct RawTurn {
    speaker: String,
    dia_id: String,
    text: String,
    #[serde(default)]
    blip_caption: Option<String>,
}

/// Reads the dataset and refuses any file but the one `LOCOMO_SHA256` names, so every run scores the same questions
pub fn load(path: &Path) -> Result<Vec<Conversation>> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let hash = format!("{:x}", Sha256::digest(&bytes));
    if hash != LOCOMO_SHA256 {
        bail!(
            "{} has sha256 {hash}, not LoCoMo's {LOCOMO_SHA256}. Download it from {URL}",
            path.display()
        );
    }
    parse(&bytes)
}

pub fn parse(bytes: &[u8]) -> Result<Vec<Conversation>> {
    let samples: Vec<RawSample> = serde_json::from_slice(bytes).context("parse LoCoMo")?;
    samples.into_iter().map(conversation).collect()
}

fn conversation(raw: RawSample) -> Result<Conversation> {
    let text = |key: &str| {
        raw.conversation
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let speaker = |key: &str| text(key).with_context(|| format!("{} has no {key}", raw.sample_id));
    let speakers = [speaker("speaker_a")?, speaker("speaker_b")?];
    let mut days = Vec::new();
    for (key, value) in &raw.conversation {
        // `session_1_date_time` and the like do not parse as a number
        let Some(number) = key
            .strip_prefix("session_")
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let turns: Vec<RawTurn> = serde_json::from_value(value.clone())
            .with_context(|| format!("{} {key}", raw.sample_id))?;
        let date = text(&format!("session_{number}_date_time")).unwrap_or_default();
        days.push(Day {
            number,
            started: timestamp(&date),
            date,
            lines: turns
                .into_iter()
                .map(|turn| Line {
                    speaker: turn.speaker,
                    dia_id: turn.dia_id,
                    text: turn.text,
                    caption: turn.blip_caption,
                })
                .collect(),
        });
    }
    days.sort_by_key(|day| day.number);
    let questions = raw
        .qa
        .into_iter()
        .map(|qa| Question {
            question: qa.question,
            answer: qa.answer.and_then(|answer| match answer {
                Value::String(text) => Some(text),
                Value::Null => None,
                other => Some(other.to_string()),
            }),
            evidence: qa.evidence.iter().flat_map(|ids| turn_ids(ids)).collect(),
            category: qa.category,
        })
        .collect();
    Ok(Conversation {
        id: raw.sample_id,
        speakers,
        days,
        questions,
    })
}

/// A few evidence entries hold several ids in one string, split by `;` or spaces, and two are malformed
fn turn_ids(entry: &str) -> Vec<String> {
    entry
        .split(|c: char| c == ';' || c.is_whitespace())
        .filter(|id| {
            id.strip_prefix('D')
                .and_then(|rest| rest.split_once(':'))
                .is_some_and(|(day, turn)| {
                    !day.is_empty()
                        && !turn.is_empty()
                        && day.bytes().chain(turn.bytes()).all(|b| b.is_ascii_digit())
                })
        })
        .map(str::to_string)
        .collect()
}

/// `1:56 pm on 8 May, 2023` as `2023-05-08T13:56:00Z`, the format of a session's `started`
fn timestamp(date: &str) -> Option<String> {
    let (time, day) = date.split_once(" on ")?;
    let (clock, half) = time.trim().split_once(' ')?;
    let (hour, minute) = clock.split_once(':')?;
    let (hour, minute): (u32, u32) = (hour.parse().ok()?, minute.parse().ok()?);
    let hour = match half.to_ascii_lowercase().as_str() {
        "am" if hour == 12 => 0,
        "pm" if hour < 12 => hour + 12,
        "am" | "pm" => hour,
        _ => return None,
    };
    let day = day.replace(',', " ");
    let mut parts = day.split_whitespace();
    let date: u32 = parts.next()?.parse().ok()?;
    let name = parts.next()?.to_ascii_lowercase();
    let month = MONTHS.iter().position(|month| *month == name)? + 1;
    let year: u32 = parts.next()?.parse().ok()?;
    (hour < 24 && minute < 60 && (1..=31).contains(&date))
        .then(|| format!("{year:04}-{month:02}-{date:02}T{hour:02}:{minute:02}:00Z"))
}

/// Questions of one conversation filter on this project, so each searches only its own sessions
pub fn project(conversation: &str) -> String {
    format!("locomo-{conversation}")
}

pub fn sessions(conversation: &Conversation) -> Vec<Session> {
    let [first, second] = &conversation.speakers;
    conversation
        .days
        .iter()
        .map(|day| Session {
            agent: AGENT.to_string(),
            id: format!("{}-s{}", conversation.id, day.number),
            title: Some(format!(
                "{first} and {second}, session {}, {}",
                day.number, day.date
            )),
            project: Some(project(&conversation.id)),
            started: day.started.clone(),
            updated: day.started.clone(),
            turns: day
                .lines
                .iter()
                .map(|line| {
                    if line.speaker == *first {
                        Turn::User(line.render())
                    } else {
                        Turn::Assistant(line.render())
                    }
                })
                .collect(),
            ..Session::default()
        })
        .collect()
}

/// Writes every session to `raw/locomo/` the way a pushed transcript lands there, and returns how many
pub fn write_archives(config: &Config, conversations: &[Conversation]) -> Result<usize> {
    let mut written = 0;
    for conversation in conversations {
        let project = project(&conversation.id);
        for session in sessions(conversation) {
            let path =
                session::archive_path(config, AGENT, &session.id, session.started.as_deref());
            let text = redact::redact(&session::render(&session, &project)).text;
            atomic_write(&path, text.as_bytes())?;
            written += 1;
        }
    }
    Ok(written)
}

/// Hits each question reads, the depth recall is measured at
pub const TOP_K: usize = 10;
/// How long a cold reranker load may take before the timed questions start
pub const WARM: Duration = Duration::from_secs(120);

#[derive(Debug, Serialize)]
pub struct HitText {
    pub path: String,
    /// The session's title, which carries its date
    pub title: String,
    /// The whole chunk the hit came from, which the answer judge reads
    pub text: String,
    /// The turns the chunk shows
    pub turns: Vec<String>,
    /// The turns the hit serves: its snippet and the turns around it, after the token budget
    pub served_turns: Vec<String>,
    /// The hit as the MCP `search` tool serves it, which `brain eval judge --served` reads
    pub served: String,
}

#[derive(Debug, Serialize)]
pub struct Answer {
    pub conversation: String,
    pub question: String,
    pub answer: Option<String>,
    pub category: u8,
    pub evidence: Vec<String>,
    pub hits: Vec<HitText>,
    pub ms: f64,
    pub reranked: bool,
}

#[derive(Debug, Serialize)]
pub struct Score {
    pub category: String,
    pub questions: usize,
    /// Share of evidence turns a hit's text shows in the top 5 and top 10
    pub turn_recall_5: f64,
    pub turn_recall_10: f64,
    /// Share of evidence turns the top 5 and top 10 hits serve, in their snippet or the turns
    /// around it. It moves with what a hit shows, where `turn_recall` moves only with the ranking
    pub served_recall_5: f64,
    pub served_recall_10: f64,
    /// Share of questions with every evidence turn shown in the top 10
    pub all_evidence_10: f64,
    /// Share of evidence sessions among the top 10 hits' archives
    pub session_recall_10: f64,
    /// Reciprocal rank of the first hit showing an evidence turn
    pub mrr: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub reranked: f64,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub dataset: &'static str,
    pub ran_at: String,
    pub scores: Vec<Score>,
    /// Against `--base`, when one is given
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changes: Option<Changes>,
    /// Questions searched without a vector list, as when the query vector was late. Such a search
    /// ranks on one list, so two runs that differ here differ in their scores for that alone
    pub keyword_only: u64,
    pub answers: Vec<Answer>,
    /// What the MCP `get` tool returns for each session a hit points at, by path, which
    /// `brain eval judge --two-step` opens
    pub opened: BTreeMap<String, String>,
    /// The machine's load before and after the run. A run with `loaded` set is not a number to report
    #[serde(skip_serializing_if = "Option::is_none")]
    pub load: Option<Seen>,
    /// Whether the run built its index or reused a kept one, with the key and the ingest seconds
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<Used>,
}

#[derive(Deserialize)]
struct BaseReport {
    answers: Vec<BaseAnswer>,
}

#[derive(Deserialize)]
struct BaseAnswer {
    conversation: String,
    question: String,
    evidence: Vec<String>,
    hits: Vec<BaseHit>,
}

#[derive(Deserialize)]
struct BaseHit {
    turns: Vec<String>,
}

/// Whether the top 10 hits show every evidence turn, the question `all@10` counts
fn found_in_top(evidence: &[String], hits: &[&[String]]) -> bool {
    evidence
        .iter()
        .all(|id| hits.iter().take(TOP_K).any(|turns| turns.contains(id)))
}

/// Wins and losses of `answers` against the report at `base`, matched by conversation and
/// question. A question missing on either side counts in neither
fn changes_against(base: &Path, answers: &[Answer]) -> Result<Changes> {
    let text = fs::read_to_string(base).with_context(|| format!("read {}", base.display()))?;
    let base: BaseReport = serde_json::from_str(&text)
        .with_context(|| format!("parse {} as a locomo report", base.display()))?;
    let before: HashMap<(&str, &str), bool> = base
        .answers
        .iter()
        .map(|answer| {
            let hits: Vec<&[String]> = answer.hits.iter().map(|hit| &hit.turns[..]).collect();
            (
                (answer.conversation.as_str(), answer.question.as_str()),
                found_in_top(&answer.evidence, &hits),
            )
        })
        .collect();
    let mut changes = Changes::default();
    for answer in answers {
        let key = (answer.conversation.as_str(), answer.question.as_str());
        if let Some(before) = before.get(&key) {
            let hits: Vec<&[String]> = answer.hits.iter().map(|hit| &hit.turns[..]).collect();
            changes.record(
                answer.category,
                Grade::from(*before),
                Grade::from(found_in_top(&answer.evidence, &hits)),
            );
        }
    }
    Ok(changes)
}

/// Turn ids such as `D1:3` in the `(D1:3)` form each rendered line carries
fn shown_turns(text: &str) -> Vec<String> {
    text.split('(')
        .filter_map(|part| part.split_once(')').map(|(id, _)| id))
        .flat_map(turn_ids)
        .collect()
}

/// Characters of a turn's text a snippet must hold to show that turn
const SHOWN_CHARS: usize = 24;

/// `text` with every run of whitespace as one space, and one after its last word
pub(super) fn squash(text: &str) -> Vec<char> {
    text.split_whitespace()
        .flat_map(|word| word.chars().chain([' ']))
        .collect()
}

/// The turns of the hit's session that `text` shows, by their id or by a stretch of their text,
/// since a chunk can start or end inside a line and cut its id off
fn covered_turns(conversation: &Conversation, path: &str, text: &str) -> Vec<String> {
    let mut turns = shown_turns(text);
    let day = Path::new(path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.strip_prefix(&format!("{}-s", conversation.id)))
        .and_then(|number| number.parse::<u32>().ok());
    let Some(day) =
        day.and_then(|number| conversation.days.iter().find(|day| day.number == number))
    else {
        return turns;
    };
    let shown: String = squash(text).into_iter().collect();
    for line in &day.lines {
        let text = squash(&line.text);
        let shows = if text.len() <= SHOWN_CHARS {
            shown.contains(&text.iter().collect::<String>())
        } else {
            text.windows(SHOWN_CHARS)
                .step_by(SHOWN_CHARS / 2)
                .any(|window| shown.contains(&window.iter().collect::<String>()))
        };
        if shows && !turns.contains(&line.dia_id) {
            turns.push(line.dia_id.clone());
        }
    }
    turns
}

/// The text of a hit an agent reads: the snippet, its second turn and the turns around it
fn served_text(hit: &Hit) -> String {
    let turns: Vec<&str> = hit
        .served_turns()
        .into_iter()
        .map(|(_, text)| text)
        .collect();
    turns.join("\n")
}

/// The archive of a turn's session, such as `conv-26-s3` for `D3:7`
pub(crate) fn session_of(conversation: &str, turn: &str) -> Option<String> {
    let day = turn.strip_prefix('D')?.split_once(':')?.0;
    Some(format!("{conversation}-s{day}"))
}

/// Scores each answerable question of `part`, at most `limit` of them, on the index `--index`
/// keeps, or on a temporary one, and counts wins and losses against the report at `base`
pub fn run(
    data: &Path,
    out: Option<&Path>,
    limit: Option<usize>,
    part: Part,
    base: Option<&Path>,
    index: &Options,
    log: &mut Log,
) -> Result<Report> {
    let source = Source {
        options: index,
        writer: &Writer::open_embedding,
        vectors_within: Duration::from_hours(4),
    };
    let mut report = run_on(&load(data)?, LOCOMO_SHA256, limit, part, &source, log)?;
    report.changes = base
        .map(|base| changes_against(base, &report.answers))
        .transpose()?;
    report.load = log.load_after();
    if let Some(out) = out {
        let json = serde_json::to_vec_pretty(&report).context("serialize the report")?;
        atomic_write(out, &json)?;
    }
    Ok(report)
}

/// `run` on parsed conversations of the file with the sha256 `dataset`. Every session is ingested
/// whatever `limit` and `part` are, so the key's selection is every conversation
pub fn run_on(
    conversations: &[Conversation],
    dataset: &str,
    limit: Option<usize>,
    part: Part,
    source: &Source<'_>,
    log: &mut Log,
) -> Result<Report> {
    let ids: Vec<&str> = conversations
        .iter()
        .map(|conversation| conversation.id.as_str())
        .collect();
    let key = Key::new(
        "locomo",
        dataset,
        index::selection("all", &ids),
        LOCOMO_DOCUMENTS,
    );
    let opened = index::open(source, key, &|config| write_archives(config, conversations))?;
    let mut report = ask_all(
        &opened.config,
        &opened.writer,
        conversations,
        limit,
        part,
        Some(&opened.used),
        log,
    )?;
    report.index = Some(opened.used);
    Ok(report)
}

pub fn evaluate(
    config: &Config,
    writer: &Writer,
    conversations: &[Conversation],
    limit: Option<usize>,
    part: Part,
    vectors_within: Duration,
    log: &mut Log,
) -> Result<Report> {
    ingest::ingest(config, writer)?;
    wait_for_vectors(config, vectors_within)?;
    ask_all(config, writer, conversations, limit, part, None, log)
}

/// The searches alone, on an index that holds every session and its vectors. `used` is the index
/// the debug log header names
pub fn ask_all(
    config: &Config,
    writer: &Writer,
    conversations: &[Conversation],
    limit: Option<usize>,
    part: Part,
    used: Option<&Used>,
    log: &mut Log,
) -> Result<Report> {
    writer.warm_rerank(WARM);
    log.header(&Header::new("locomo", config, writer), used)?;
    let index = sqlite::reader(&config.index_db())?;
    let mut chunk_text = index.prepare("SELECT text FROM chunks WHERE id = ?1")?;
    let mut answers = Vec::new();
    let keyword_only_before = writer.searches().keyword_only;
    let mut ids: BTreeMap<String, String> = BTreeMap::new();
    'questions: for conversation in conversations {
        let filters = Filters {
            project: Some(project(&conversation.id)),
            source: Some(config::SESSIONS.to_string()),
            limit: TOP_K,
            vector_wait: log.vector_wait(),
            debug: log.ask(),
            ..Filters::default()
        };
        for question in conversation
            .questions
            .iter()
            .filter(|q| q.answerable() && part.keeps(&conversation.id, &q.question))
        {
            if limit.is_some_and(|limit| answers.len() >= limit) {
                break 'questions;
            }
            let started = Instant::now();
            let mut found =
                search_with(config, writer, &question.question, &filters, &Access::all())?;
            let record = found.trace.take();
            let mut hits = Vec::new();
            for hit in found.hits.into_iter().take(TOP_K) {
                ids.entry(hit.path.clone())
                    .or_insert_with(|| hit.id.clone());
                let text: String = chunk_text
                    .query_row([hit.chunk_id], |row| row.get(0))
                    .unwrap_or_else(|_| hit.snippet.clone());
                hits.push(HitText {
                    turns: covered_turns(conversation, &hit.path, &text),
                    served_turns: covered_turns(conversation, &hit.path, &served_text(&hit)),
                    path: hit.path.clone(),
                    title: hit.title.clone(),
                    text,
                    served: served_json(hit)?,
                });
            }
            // The trace is built after the search's last stage, so its time is not the search's
            let traced = Duration::from_micros(record.as_ref().map_or(0, |record| record.trace_us));
            let ms = started.elapsed().saturating_sub(traced).as_secs_f64() * 1000.0;
            if let Some(record) = record {
                let wanted: Vec<Wanted> = question
                    .evidence
                    .iter()
                    .map(|id| Wanted {
                        id: id.clone(),
                        rank: hits
                            .iter()
                            .position(|hit| hit.turns.contains(id))
                            .map(|at| at + 1),
                        paths: session_of(&conversation.id, id)
                            .map(|session| format!("/{session}.md"))
                            .into_iter()
                            .collect(),
                    })
                    .collect();
                log.question(QuestionLine::new(
                    &conversation.id,
                    &question.question,
                    &question.category.to_string(),
                    &wanted,
                    *record,
                ))?;
            }
            answers.push(Answer {
                conversation: conversation.id.clone(),
                question: question.question.clone(),
                answer: question.answer.clone(),
                category: question.category,
                evidence: question.evidence.clone(),
                ms,
                reranked: found.reranked,
                hits,
            });
        }
    }
    let mut by_category: BTreeMap<String, Vec<&Answer>> = BTreeMap::new();
    for answer in &answers {
        by_category
            .entry(format!("{}", answer.category))
            .or_default()
            .push(answer);
        by_category
            .entry("all".to_string())
            .or_default()
            .push(answer);
    }
    let scores = by_category
        .into_iter()
        .map(|(category, answers)| score(category, &answers))
        .collect();
    let mut opened = BTreeMap::new();
    for (path, id) in ids {
        // A reader logs no use, which a later run on a kept index would rank by
        let note = get_with(config, &Writer::reader_only(), &id, &Access::all())?;
        opened.insert(path, serde_json::to_string(&note)?);
    }
    Ok(Report {
        dataset: LOCOMO_SHA256,
        ran_at: clock::now_utc(),
        scores,
        changes: None,
        keyword_only: writer.searches().keyword_only - keyword_only_before,
        answers,
        opened,
        load: None,
        index: None,
    })
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "counts of questions and turns are far below 2^52, so they convert to f64 exactly"
)]
fn score(category: String, answers: &[&Answer]) -> Score {
    let n = answers.len().max(1) as f64;
    let mut recall_5 = 0.0;
    let mut recall_10 = 0.0;
    let mut served_5 = 0.0;
    let mut served_10 = 0.0;
    let mut all_10 = 0.0;
    let mut sessions_10 = 0.0;
    let mut mrr = 0.0;
    let mut times = Vec::new();
    let mut reranked = 0.0;
    for answer in answers {
        let shown = |k: usize| -> Vec<&String> {
            answer
                .hits
                .iter()
                .take(k)
                .flat_map(|hit| &hit.turns)
                .collect()
        };
        let evidence = answer.evidence.len().max(1) as f64;
        let found_5 = answer
            .evidence
            .iter()
            .filter(|id| shown(5).contains(id))
            .count();
        let found_10 = answer
            .evidence
            .iter()
            .filter(|id| shown(10).contains(id))
            .count();
        let served = |k: usize| {
            let shown: Vec<&String> = answer
                .hits
                .iter()
                .take(k)
                .flat_map(|hit| &hit.served_turns)
                .collect();
            answer
                .evidence
                .iter()
                .filter(|id| shown.contains(id))
                .count() as f64
        };
        served_5 += served(5) / evidence;
        served_10 += served(10) / evidence;
        recall_5 += found_5 as f64 / evidence;
        recall_10 += found_10 as f64 / evidence;
        if found_10 == answer.evidence.len() {
            all_10 += 1.0;
        }
        let wanted: Vec<String> = answer
            .evidence
            .iter()
            .filter_map(|id| session_of(&answer.conversation, id))
            .collect();
        let hit_sessions = wanted
            .iter()
            .filter(|session| {
                answer
                    .hits
                    .iter()
                    .any(|hit| hit.path.ends_with(&format!("/{session}.md")))
            })
            .count();
        sessions_10 += hit_sessions as f64 / wanted.len().max(1) as f64;
        if let Some(rank) = answer
            .hits
            .iter()
            .position(|hit| hit.turns.iter().any(|id| answer.evidence.contains(id)))
        {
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
        category,
        questions: answers.len(),
        turn_recall_5: recall_5 / n,
        turn_recall_10: recall_10 / n,
        served_recall_5: served_5 / n,
        served_recall_10: served_10 / n,
        all_evidence_10: all_10 / n,
        session_recall_10: sessions_10 / n,
        mrr: mrr / n,
        p50_ms: pct(50),
        p95_ms: pct(95),
        reranked: reranked / n,
    }
}

/// The scores as a table, one row per category
pub fn table(report: &Report) -> String {
    let mut out = String::from(
        "category  questions  turn@5  turn@10  served@5  served@10  all@10  session@10  mrr    p50ms  p95ms  reranked\n",
    );
    for score in &report.scores {
        let _ = writeln!(
            out,
            "{:<9} {:>9}  {:>6.3}  {:>7.3}  {:>8.3}  {:>9.3}  {:>6.3}  {:>10.3}  {:.3}  {:>5.0}  {:>5.0}  {:>8.2}",
            score.category,
            score.questions,
            score.turn_recall_5,
            score.turn_recall_10,
            score.served_recall_5,
            score.served_recall_10,
            score.all_evidence_10,
            score.session_recall_10,
            score.mrr,
            score.p50_ms,
            score.p95_ms,
            score.reranked
        );
    }
    if let Some(changes) = &report.changes {
        out.push_str(&changes.table());
    }
    if report.keyword_only > 0 {
        let _ = writeln!(
            out,
            "{} of {} searches ran on keywords only, their query vector was late or missing. Compare runs only when this number is close",
            report.keyword_only,
            report.answers.len()
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::thread;

    use super::*;
    use crate::eval::EVAL_VECTOR_WAIT;
    use crate::eval::debug::{Paths, Start};
    use crate::eval::lost;
    use crate::eval::preflight::Load;
    use crate::ml::device::Device;
    use crate::ml::embed::{Embedder, HashEmbedder, MODEL_DIM, MODEL_NAME};
    use crate::read::bench::config_at;
    use crate::read::search::SessionTurn;
    use crate::store::filters::QUERY_VECTOR_WAIT;

    /// Two sessions of one conversation in the dataset's shape, with the quirks the real file has
    const SAMPLE: &str = r#"[{
        "sample_id": "conv-1",
        "conversation": {
            "speaker_a": "Caroline",
            "speaker_b": "Melanie",
            "session_2_date_time": "12:05 am on 9 May, 2023",
            "session_2": [
                {"speaker": "Melanie", "dia_id": "D2:1", "text": "I ran a charity race.", "blip_caption": "a runner at a finish line", "img_url": ["x"]},
                {"speaker": "Caroline", "dia_id": "D2:2", "text": "For mental health?"}
            ],
            "session_1_date_time": "1:56 pm on 8 May, 2023",
            "session_1": [
                {"speaker": "Caroline", "dia_id": "D1:1", "text": "I went to a support group yesterday."}
            ]
        },
        "qa": [
            {"question": "When did Caroline go to the support group?", "answer": "7 May 2023", "evidence": ["D1:1"], "category": 2},
            {"question": "What year?", "answer": 2023, "evidence": ["D1:1; D2:2", "D", "D:11:26"], "category": 1},
            {"question": "What did Melanie realize?", "evidence": ["D2:1"], "category": 5, "adversarial_answer": "x"}
        ]
    }]"#;

    #[test]
    fn parses_days_in_order_with_their_dates_and_cleans_the_evidence() {
        let conversations = parse(SAMPLE.as_bytes()).unwrap();
        let conversation = &conversations[0];
        assert_eq!(conversation.speakers, ["Caroline", "Melanie"]);
        let numbers: Vec<u32> = conversation.days.iter().map(|day| day.number).collect();
        assert_eq!(numbers, [1, 2]);
        assert_eq!(
            conversation.days[0].started.as_deref(),
            Some("2023-05-08T13:56:00Z")
        );
        assert_eq!(
            conversation.days[1].started.as_deref(),
            Some("2023-05-09T00:05:00Z")
        );
        let [when, year, adversarial] = &conversation.questions[..] else {
            panic!("three questions");
        };
        assert_eq!(when.answer.as_deref(), Some("7 May 2023"));
        assert_eq!(year.answer.as_deref(), Some("2023"));
        assert_eq!(year.evidence, ["D1:1", "D2:2"]);
        assert!(when.answerable() && year.answerable());
        assert!(!adversarial.answerable());
        assert_eq!(adversarial.answer, None);
    }

    #[test]
    fn a_session_title_names_its_speakers_and_its_date() {
        let conversations = parse(SAMPLE.as_bytes()).unwrap();
        let title = sessions(&conversations[0])[0].title.clone().unwrap();
        assert!(
            title.starts_with("Caroline and Melanie, session "),
            "{title}"
        );
        assert!(title.ends_with(", 1:56 pm on 8 May, 2023"), "{title}");
    }

    #[test]
    fn timestamps_cover_noon_and_midnight_and_refuse_other_shapes() {
        assert_eq!(
            timestamp("12:30 pm on 1 January, 2024").as_deref(),
            Some("2024-01-01T12:30:00Z")
        );
        assert_eq!(
            timestamp("12:30 am on 31 December, 2023").as_deref(),
            Some("2023-12-31T00:30:00Z")
        );
        assert_eq!(timestamp("yesterday"), None);
        assert_eq!(timestamp("1:56 xm on 8 May, 2023"), None);
        assert_eq!(timestamp("1:56 pm on 8 Mayo, 2023"), None);
    }

    #[test]
    fn writes_one_session_archive_per_day_with_speakers_and_turn_ids() {
        let root = tempfile::tempdir().unwrap();
        let config = config_at(root.path());
        let conversations = parse(SAMPLE.as_bytes()).unwrap();
        assert_eq!(write_archives(&config, &conversations).unwrap(), 2);
        let raw = config.raw_dir().join(AGENT).join("2023-05");
        let first = fs::read_to_string(raw.join("conv-1-s1.md")).unwrap();
        assert!(first.contains("project: locomo-conv-1"), "{first}");
        assert!(first.contains("type: session"), "{first}");
        assert!(first.contains("1:56 pm on 8 May, 2023"), "{first}");
        assert!(
            first.contains("## user\n\nCaroline (D1:1): I went to a support group yesterday."),
            "{first}"
        );
        let second = fs::read_to_string(raw.join("conv-1-s2.md")).unwrap();
        assert!(
            second.contains(
                "## assistant\n\nMelanie (D2:1): I ran a charity race. [shares a photo: a runner at a finish line]"
            ),
            "{second}"
        );
    }

    #[test]
    #[ignore = "reads the real dataset, run with BRAIN_LOCOMO=<path to locomo10.json> cargo test -- --ignored locomo_counts"]
    fn locomo_counts() {
        let path = env::var("BRAIN_LOCOMO").expect("BRAIN_LOCOMO names the dataset");
        let conversations = load(Path::new(&path)).unwrap();
        assert_eq!(conversations.len(), 10);
        let days: usize = conversations.iter().map(|c| c.days.len()).sum();
        let lines: usize = conversations
            .iter()
            .flat_map(|c| &c.days)
            .map(|day| day.lines.len())
            .sum();
        let answerable = conversations
            .iter()
            .flat_map(|c| &c.questions)
            .filter(|q| q.answerable())
            .count();
        assert_eq!((days, lines, answerable), (272, 5882, 1536));
        assert!(
            conversations
                .iter()
                .flat_map(|c| &c.days)
                .all(|day| day.started.is_some())
        );
    }

    #[test]
    fn load_refuses_a_file_that_is_not_the_pinned_dataset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locomo10.json");
        fs::write(&path, SAMPLE).unwrap();
        let err = load(&path).err().expect("a different file must be refused");
        assert!(err.to_string().contains(LOCOMO_SHA256), "{err}");
    }

    #[test]
    fn evaluate_finds_the_evidence_turn_of_a_question() {
        let root = tempfile::tempdir().unwrap();
        let config = config_at(root.path());
        let conversations = parse(SAMPLE.as_bytes()).unwrap();
        write_archives(&config, &conversations).unwrap();
        let embedder = HashEmbedder::new(MODEL_NAME, MODEL_DIM, Device::Cpu);
        let writer =
            Writer::spawn_configured(&config, Some(Box::new(embedder)), None, None).unwrap();
        let report = evaluate(
            &config,
            &writer,
            &conversations,
            None,
            Part::All,
            Duration::from_secs(60),
            &mut Log::off(),
        )
        .unwrap();
        let support = report
            .answers
            .iter()
            .find(|answer| answer.question.contains("support group"))
            .expect("the support group question ran");
        assert!(
            support
                .hits
                .iter()
                .take(3)
                .any(|hit| hit.turns.contains(&"D1:1".to_string())),
            "{:?}",
            support.hits
        );
        // Each hit's session is opened as the MCP `get` tool returns it, for the two-step judge
        for hit in report.answers.iter().flat_map(|answer| &answer.hits) {
            let note: Value = serde_json::from_str(&report.opened[&hit.path]).unwrap();
            assert_eq!(note["path"], Value::from(hit.path.clone()));
            assert!(
                note["body"].as_str().unwrap().contains("Caroline"),
                "{note}"
            );
        }
        let all = report
            .scores
            .iter()
            .find(|score| score.category == "all")
            .unwrap();
        assert_eq!(all.questions, 2);
        assert!(all.session_recall_10 > 0.0, "{all:?}");
    }

    /// Embeds documents and fails every query embed
    struct NoQuery(HashEmbedder);

    impl Embedder for NoQuery {
        fn model_name(&self) -> &str {
            self.0.model_name()
        }

        fn dim(&self) -> i32 {
            self.0.dim()
        }

        fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<i8>>> {
            self.0.embed(texts)
        }

        fn embed_query(&mut self, _text: &str) -> Result<Vec<i8>> {
            bail!("the model is gone")
        }
    }

    #[test]
    fn the_report_counts_the_questions_searched_without_vectors() {
        let root = tempfile::tempdir().unwrap();
        let config = config_at(root.path());
        let conversations = parse(SAMPLE.as_bytes()).unwrap();
        write_archives(&config, &conversations).unwrap();
        let embedder = NoQuery(HashEmbedder::new(MODEL_NAME, MODEL_DIM, Device::Cpu));
        let writer =
            Writer::spawn_configured(&config, Some(Box::new(embedder)), None, None).unwrap();
        let report = evaluate(
            &config,
            &writer,
            &conversations,
            None,
            Part::All,
            Duration::from_secs(60),
            &mut Log::off(),
        )
        .unwrap();
        assert_eq!(report.keyword_only, 2);
        assert!(
            table(&report).contains("2 of 2 searches ran on keywords only"),
            "{}",
            table(&report)
        );
    }

    /// Embeds documents at once and takes `HELD` for each query embed, past the live wait and
    /// the evidence deadline and far inside the eval's wait
    struct SlowQuery(HashEmbedder);

    const HELD: Duration = Duration::from_millis(600);

    impl Embedder for SlowQuery {
        fn model_name(&self) -> &str {
            self.0.model_name()
        }

        fn dim(&self) -> i32 {
            self.0.dim()
        }

        fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<i8>>> {
            self.0.embed(texts)
        }

        fn embed_query(&mut self, text: &str) -> Result<Vec<i8>> {
            thread::sleep(HELD);
            self.0.embed_query(text)
        }
    }

    /// A report of the sample from a fresh index whose query embeds take `HELD`
    fn report_with_slow_queries(query_wait: Duration) -> Report {
        let root = tempfile::tempdir().unwrap();
        let config = config_at(root.path());
        let conversations = parse(SAMPLE.as_bytes()).unwrap();
        write_archives(&config, &conversations).unwrap();
        let embedder = SlowQuery(HashEmbedder::new(MODEL_NAME, MODEL_DIM, Device::Cpu));
        let writer =
            Writer::spawn_configured(&config, Some(Box::new(embedder)), None, None).unwrap();
        let mut log = Log::open(
            &Paths::default(),
            Start {
                vector_wait: Some(query_wait),
                ..Start::default()
            },
        )
        .unwrap();
        evaluate(
            &config,
            &writer,
            &conversations,
            None,
            Part::All,
            Duration::from_secs(60),
            &mut log,
        )
        .unwrap()
    }

    #[test]
    fn the_eval_waits_for_a_query_vector_the_live_wait_gives_up_on() {
        assert!(QUERY_VECTOR_WAIT < HELD && HELD < EVAL_VECTOR_WAIT);
        let waited = report_with_slow_queries(EVAL_VECTOR_WAIT);
        assert_eq!(waited.keyword_only, 0);
        // The wait is not charged to the evidence deadline, so the hits still carry their turns
        for answer in &waited.answers {
            assert!(!answer.hits.is_empty(), "{}", answer.question);
            for hit in &answer.hits {
                assert!(!hit.served.contains("\"skipped\":true"), "{}", hit.served);
            }
        }
        let live = report_with_slow_queries(QUERY_VECTOR_WAIT);
        assert_eq!(live.keyword_only, 2);
    }

    #[test]
    fn the_debug_log_and_the_trace_file_hold_one_line_per_question_with_its_gold_ranks() {
        let root = tempfile::tempdir().unwrap();
        let config = config_at(root.path());
        let conversations = parse(SAMPLE.as_bytes()).unwrap();
        write_archives(&config, &conversations).unwrap();
        let embedder = HashEmbedder::new(MODEL_NAME, MODEL_DIM, Device::Cpu);
        let writer =
            Writer::spawn_configured(&config, Some(Box::new(embedder)), None, None).unwrap();
        let run = |log: &mut Log| {
            evaluate(
                &config,
                &writer,
                &conversations,
                None,
                Part::All,
                Duration::from_secs(60),
                log,
            )
            .unwrap()
        };
        let quiet = run(&mut Log::off());
        let paths = Paths {
            debug: Some(root.path().join("logs/run.debug.jsonl")),
            trace: Some(root.path().join("logs/run.trace.jsonl")),
        };
        let forced = Seen {
            loaded: true,
            ..Seen::default()
        };
        let mut log = Log::open(
            &paths,
            Start {
                seen: Some(forced),
                read: Some(Box::new(Load::default)),
                vector_wait: None,
                depth: None,
            },
        )
        .unwrap();
        let logged = run(&mut log);
        assert!(
            log.load_after()
                .is_some_and(|seen| seen.loaded && seen.after.is_some())
        );
        let (path, footer) = log.finish().unwrap().expect("the run has a debug log");
        let hits = |report: &Report| -> Vec<Vec<String>> {
            report
                .answers
                .iter()
                .map(|answer| answer.hits.iter().map(|hit| hit.path.clone()).collect())
                .collect()
        };
        assert_eq!(
            hits(&quiet),
            hits(&logged),
            "the debug log changed the hits"
        );
        let all = |report: &Report| report.scores.last().map(|score| score.p50_ms);
        eprintln!(
            "locomo fixture p50: {:?} ms without the debug log, {:?} ms with it",
            all(&quiet),
            all(&logged)
        );

        let lines = |path: &Path| -> Vec<Value> {
            fs::read_to_string(path)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).expect("each line is one JSON object"))
                .collect()
        };
        let debug = lines(&path);
        let kinds: Vec<&str> = debug
            .iter()
            .filter_map(|line| line["kind"].as_str())
            .collect();
        assert_eq!(kinds, ["header", "question", "question", "footer"]);
        assert_eq!(debug[0]["set"], "locomo");
        assert_eq!(debug[0]["embed_model"], MODEL_NAME);
        assert_eq!(debug[0]["load"]["loaded"], true, "a forced run is marked");
        assert_eq!(debug[3]["load"]["loaded"], true, "{}", debug[3]);
        assert!(debug[3]["load"]["after"].is_object(), "{}", debug[3]);
        assert_eq!(debug[3]["questions"], 2);
        assert_eq!(footer.questions, 2);
        let without = debug[1..3]
            .iter()
            .filter(|line| line["vectors"] != "ran")
            .count();
        assert_eq!(footer.keyword_only, without);
        assert!(
            debug[1].get("trace").is_none(),
            "the debug log holds no trace"
        );

        let traced = lines(paths.trace.as_deref().unwrap());
        assert_eq!(traced.len(), 2, "one line per question");
        let support = traced
            .iter()
            .find(|line| line["question"].as_str().unwrap().contains("support group"))
            .expect("the support group question ran");
        assert_eq!(support["category"], "2");
        let gold = &support["gold"][0];
        assert_eq!(gold["id"], "D1:1");
        assert!(
            gold["rank"].as_u64().is_some_and(|rank| rank <= 3),
            "{gold}"
        );
        let rank = gold["lists"]["sessions"]
            .as_u64()
            .expect("the session list holds the gold session");
        let sessions = support["trace"]["lists"]
            .as_array()
            .unwrap()
            .iter()
            .find(|list| list["name"] == "sessions")
            .expect("the trace names the session list");
        let row = &sessions["top"][usize::try_from(rank).unwrap() - 1];
        assert!(
            row["path"].as_str().unwrap().ends_with("/conv-1-s1.md"),
            "rank {rank} of the session list is {row}"
        );
        assert_eq!(gold["lists"]["notes"], Value::Null, "{gold}");

        let text = lost::report(&path, paths.trace.as_deref()).unwrap();
        assert!(
            text.starts_with("WARNING: this run ran on a busy machine"),
            "{text}"
        );
        assert!(text.contains("\n2 questions, "), "{text}");
        assert!(text.contains("category 2: "), "{text}");
        assert!(
            text.contains("found in the base run and lost in this one: 0"),
            "{text}"
        );
    }

    #[test]
    fn served_turn_recall_counts_the_turns_the_hits_serve_not_the_ones_their_chunks_hold() {
        let hit = |turns: &[&str], served: &[&str]| HitText {
            path: String::new(),
            title: String::new(),
            text: String::new(),
            turns: turns.iter().map(|turn| (*turn).to_string()).collect(),
            served_turns: served.iter().map(|turn| (*turn).to_string()).collect(),
            served: String::new(),
        };
        let answer = |category: u8, evidence: &[&str], hits: Vec<HitText>| Answer {
            conversation: "conv-1".into(),
            question: String::new(),
            answer: None,
            category,
            evidence: evidence.iter().map(|id| (*id).to_string()).collect(),
            hits,
            ms: 0.0,
            reranked: false,
        };
        let mut hits: Vec<HitText> = (0..5).map(|_| hit(&[], &[])).collect();
        hits.push(hit(&["D1:1", "D1:2"], &["D1:2"]));
        let answers = [
            // Both turns are in the sixth hit's chunk, and it serves one of them
            answer(1, &["D1:1", "D1:2"], hits),
            answer(2, &["D2:1"], vec![hit(&["D2:1", "D2:2"], &["D2:1"])]),
            answer(2, &["D2:2"], vec![hit(&["D2:1", "D2:2"], &["D2:1"])]),
        ];
        let of = |category: &str| {
            let picked: Vec<&Answer> = answers
                .iter()
                .filter(|answer| category == "all" || category == answer.category.to_string())
                .collect();
            let score = score(category.to_string(), &picked);
            (
                score.turn_recall_5,
                score.turn_recall_10,
                score.served_recall_5,
                score.served_recall_10,
            )
        };
        assert_eq!(of("1"), (0.0, 1.0, 0.0, 0.5));
        assert_eq!(of("2"), (1.0, 1.0, 0.5, 0.5));
        assert_eq!(of("all"), (2.0 / 3.0, 1.0, 1.0 / 3.0, 0.5));
    }

    #[test]
    fn the_report_holds_the_turns_each_hit_serves_and_the_table_shows_their_recall() {
        let turn = |role: &str, text: &str| SessionTurn {
            role: role.into(),
            text: text.into(),
        };
        let hit: Hit = serde_json::from_value(serde_json::json!({
            "id": "index:1",
            "path": "sessions/locomo/2023-05/conv-1-s1.md",
            "title": "t",
            "type": "session",
            "scope": "project",
            "project": null,
            "status": "active",
            "heading": null,
            "snippet": "Caroline (D1:1): I went to a support group yesterday.",
            "score": 1.0,
            "url": null,
            "evidence": {
                "before": turn("assistant", "Melanie (D1:2): How was it?"),
                "after": null,
                "later": [turn("user", "It was good, the kayak trip is next week I think.")],
                "distilled": [],
            },
        }))
        .unwrap();
        let text = served_text(&hit);
        assert!(text.contains("(D1:1)") && text.contains("(D1:2)"), "{text}");
        assert!(text.contains("the kayak trip is next week"), "{text}");

        let root = tempfile::tempdir().unwrap();
        let config = config_at(root.path());
        let conversations = parse(SAMPLE.as_bytes()).unwrap();
        write_archives(&config, &conversations).unwrap();
        let embedder = HashEmbedder::new(MODEL_NAME, MODEL_DIM, Device::Cpu);
        let writer =
            Writer::spawn_configured(&config, Some(Box::new(embedder)), None, None).unwrap();
        let report = evaluate(
            &config,
            &writer,
            &conversations,
            None,
            Part::All,
            Duration::from_secs(60),
            &mut Log::off(),
        )
        .unwrap();
        let when = &report.answers[0];
        assert_eq!(when.evidence, ["D1:1"]);
        assert!(
            when.hits
                .iter()
                .any(|hit| hit.served_turns.contains(&"D1:1".to_string())),
            "{:?}",
            when.hits
        );
        let all = report
            .scores
            .iter()
            .find(|score| score.category == "all")
            .unwrap();
        assert!(all.served_recall_10 > 0.0, "{:?}", report.scores);
        let table = table(&report);
        assert!(
            table
                .lines()
                .next()
                .unwrap()
                .contains("turn@10  served@5  served@10  all@10"),
            "{table}"
        );
        let json = serde_json::to_value(&report).unwrap();
        assert!(json["scores"][0]["served_recall_5"].is_number(), "{json}");
        assert!(
            json["answers"][0]["hits"][0]["served_turns"].is_array(),
            "{json}"
        );
    }

    #[test]
    fn a_base_report_gives_the_questions_found_and_lost_in_the_top_10() {
        let answer = |question: &str, category: u8, turns: &[&str]| Answer {
            conversation: "conv-1".into(),
            question: question.into(),
            answer: None,
            category,
            evidence: vec!["D1:1".into(), "D2:2".into()],
            hits: vec![HitText {
                path: String::new(),
                title: String::new(),
                text: String::new(),
                turns: turns.iter().map(|turn| (*turn).to_string()).collect(),
                served_turns: Vec::new(),
                served: String::new(),
            }],
            ms: 0.0,
            reranked: false,
        };
        let entry = |question: &str, turns: &[&str]| {
            serde_json::json!({
                "conversation": "conv-1",
                "question": question,
                "evidence": ["D1:1", "D2:2"],
                "hits": [{"turns": turns}],
            })
        };
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base.json");
        fs::write(
            &base,
            serde_json::json!({"answers": [
                entry("win", &["D1:1"]),
                entry("lose", &["D1:1", "D2:2"]),
                entry("same", &["D1:1", "D2:2"]),
                entry("gone", &["D1:1"]),
            ]})
            .to_string(),
        )
        .unwrap();
        let answers = [
            answer("win", 1, &["D1:1", "D2:2"]),
            answer("lose", 1, &["D1:1"]),
            answer("same", 2, &["D2:2", "D1:1"]),
            answer("new", 2, &["D1:1", "D2:2"]),
        ];
        let changes = changes_against(&base, &answers).unwrap();
        let count = |category: &str| {
            let count = &changes.categories[category];
            (count.won, count.lost)
        };
        assert_eq!(count("1"), (1, 1));
        assert_eq!(count("all"), (1, 1));
        assert!(!changes.categories.contains_key("2"));
    }
}
