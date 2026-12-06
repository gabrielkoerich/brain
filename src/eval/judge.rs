//! `brain eval judge`: answer each question of a `brain eval locomo` or `brain eval longmemeval`
//! report from its hits with an agent command, then have a command grade the answer against the
//! dataset's, with brain's prompts or with the benchmark's own (`--protocol`)

mod looped;

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use self::looped::Stop;
pub use self::looped::{Loop, SERVER_TIMEOUT, STEPS};
use crate::eval::codemap::run_for;
use crate::eval::debug::{commit, create, write_line};
use crate::eval::hash;
use crate::eval::locomo::{self, session_of};
use crate::eval::longmemeval;
use crate::eval::preflight::load_warning;
use crate::eval::protocol::{
    LOCOMO_SHA256, LONGMEMEVAL_SHA256, Protocol, longmemeval_answer, longmemeval_grade,
    longmemeval_history, longmemeval_label, refuses, title_date,
};
use crate::serve::mcp::{GET_DESCRIPTION, SEARCH_DESCRIPTION};
use crate::text::fsio::atomic_write;
use crate::{clock, text::chunk};

/// Questions per category when not every one is judged
pub const PER_CATEGORY: usize = 50;
/// One question in this many is sealed
const SEALED_ONE_IN: u32 = 5;
/// How long one answer or grade may take
const CALL_TIMEOUT: Duration = Duration::from_secs(180);
/// Hits the two-step reader may open
const OPEN_MAX: usize = 2;
/// Characters of the one line a compact hit shows, so a `LoCoMo` hit is about 40 tokens
const COMPACT_LINE: usize = 60;

const ANSWER_PROMPT: &str = "You answer a question about a long conversation between two people, \
using only the excerpts below. Each excerpt starts with its session's date and time. Resolve a relative \
date such as \"yesterday\" or \"last week\" against the date of the session it appears in. Reply with \
the answer only, in a few words. When the excerpts do not state \
the answer but support a conclusion, give that conclusion. Use only what the excerpts say. Reply \
\"unknown\" only when nothing in the excerpts bears on the question.";

const PICK_PROMPT: &str = "You answer a question about a long conversation between two people from \
a search over its sessions. The search returned the hits below in a compact form: an id in brackets, \
the session's title, its date and one line. Opening a hit returns its whole session. Name up to two hits to open, \
the ones most likely to hold the answer. Reply with their ids only, such as \"3, 7\".";

const GRADE_PROMPT: &str = "Grade an answer to a question about a conversation against the gold \
answer. Be generous: it is CORRECT when it touches on the same thing as the gold answer, even when it \
is longer, worded differently, or gives a date in another format or as a period that holds the gold \
date. When the gold answer lists several items, the answer is CORRECT when it names at least half of \
them, and extra items it adds do not make it WRONG. A count must match the gold count. It is WRONG when it misses \
the point, contradicts the gold answer, or says unknown.";

#[derive(Debug, Deserialize)]
struct Report {
    /// The sha256 of the dataset the report was run on
    #[serde(default)]
    dataset: Option<String>,
    /// `LongMemEval` questions with no answer session, which the report leaves out
    #[serde(default)]
    abstention: Option<usize>,
    answers: Vec<Case>,
    /// What `get` returns for each session a hit points at, by path. Absent in a report from
    /// before the two-step mode
    #[serde(default)]
    opened: HashMap<String, String>,
    /// What the run's preflight saw. Absent in a report from before the preflight
    #[serde(default)]
    load: Option<LoadMark>,
}

#[derive(Debug, Deserialize)]
struct LoadMark {
    #[serde(default)]
    loaded: bool,
}

#[derive(Debug, Deserialize)]
struct Case {
    /// The question id in a `LongMemEval` report
    conversation: String,
    question: String,
    answer: Option<String>,
    category: u8,
    /// The question type, in a `LongMemEval` report only
    #[serde(default)]
    kind: Option<String>,
    /// In a `LongMemEval` report only
    #[serde(default)]
    question_date: Option<String>,
    /// The evidence turns, in a `LoCoMo` report only
    #[serde(default)]
    evidence: Vec<String>,
    hits: Vec<Hit>,
}

#[derive(Debug, Deserialize)]
struct Hit {
    #[serde(default)]
    path: String,
    #[serde(default)]
    title: String,
    text: String,
    #[serde(default)]
    served: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Judged {
    pub conversation: String,
    pub question: String,
    pub gold: String,
    pub category: u8,
    /// The question type, for a `LongMemEval` report
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub answer: Option<String>,
    /// The answer says unknown or that the context does not hold it
    pub refused: bool,
    /// `None` when a call failed, so the question counts in no score
    pub correct: Option<bool>,
    /// cl100k tokens of the excerpts the answer read, both steps in the two-step mode
    pub context_tokens: usize,
    /// The two-step mode only: what the reader opened, by path
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opened: Option<Vec<String>>,
    /// The two-step mode only: an evidence session was among those opened
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opened_right: Option<bool>,
    /// The two-step mode only: cl100k tokens of the compact hits and of what opening returned
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_tokens: Option<usize>,
    /// The loop mode only: reader calls, the answer included
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<usize>,
    /// The loop mode only: searches the reader read, the first one included, and gets
    #[serde(skip_serializing_if = "Option::is_none")]
    pub searches: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gets: Option<usize>,
    /// The loop mode only: from the first reader call to the answer, searches included
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wall_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Score {
    pub category: String,
    pub judged: usize,
    pub failed: usize,
    pub accuracy: f64,
    /// Share of the answers that refuse, which shows whether a prompt makes the reader refuse or guess
    pub refused: f64,
    pub context_tokens: f64,
    /// The two-step mode only: share of the questions whose opened hits hold an evidence session
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opened_right: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_tokens: Option<f64>,
    /// The loop mode only: means per question
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub searches: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wall_ms: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct Verdicts {
    /// Whose prompts answered and graded, which a score is reported with
    pub protocol: &'static str,
    /// The command that answered
    pub command: String,
    /// The command that graded, the same one unless `--judge-command` named another
    pub judge_command: String,
    /// The reader saw compact hits, opened up to two and answered from what `get` returned
    pub two_step: bool,
    /// The loop mode's reader calls per question, when the reader could search again and get
    #[serde(rename = "loop", skip_serializing_if = "Option::is_none")]
    pub search_loop: Option<usize>,
    /// `LongMemEval` abstention questions missing from the report, which the official score counts
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abstention_left_out: Option<usize>,
    pub scores: Vec<Score>,
    /// Against `--base`, when one is given
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changes: Option<Changes>,
    /// The report came from a run on a busy machine, so these are not numbers to report
    pub loaded: bool,
    pub questions: Vec<Judged>,
}

/// Which questions a run covers. One in five is sealed: tuning runs with `Open`, the reported
/// number comes from `Sealed`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    All,
    Open,
    Sealed,
}

impl Part {
    /// The split is a function of the conversation and the question alone, so it holds on every
    /// run and for any order of the input
    pub fn keeps(self, conversation: &str, question: &str) -> bool {
        let sealed = hash(&[conversation, question])
            .get(..8)
            .and_then(|head| u32::from_str_radix(head, 16).ok())
            .is_some_and(|n| n % SEALED_ONE_IN == 0);
        match self {
            Self::All => true,
            Self::Open => !sealed,
            Self::Sealed => sealed,
        }
    }
}

/// A question's result in one run
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grade {
    Right,
    Wrong,
}

impl From<bool> for Grade {
    fn from(right: bool) -> Self {
        if right { Self::Right } else { Self::Wrong }
    }
}

/// Questions that went from wrong to right and from right to wrong against a base run
#[derive(Debug, Default, Serialize)]
pub struct Count {
    pub won: usize,
    pub lost: usize,
}

#[derive(Debug, Default, Serialize)]
pub struct Changes {
    /// By category, and `all`
    pub categories: BTreeMap<String, Count>,
}

impl Changes {
    /// Counts one question that both runs graded
    pub fn record(&mut self, category: u8, before: Grade, after: Grade) {
        if before == after {
            return;
        }
        for key in [category.to_string(), "all".to_string()] {
            let count = self.categories.entry(key).or_default();
            if after == Grade::Right {
                count.won += 1;
            } else {
                count.lost += 1;
            }
        }
    }

    pub fn table(&self) -> String {
        let mut out = String::from("\ncategory  won  lost\n");
        for (category, count) in &self.categories {
            let _ = writeln!(out, "{category:<8}  {:>3}  {:>4}", count.won, count.lost);
        }
        out
    }
}

#[derive(Debug, Deserialize)]
struct BaseVerdicts {
    questions: Vec<BaseJudged>,
    #[serde(default)]
    loaded: bool,
}

#[derive(Debug, Deserialize)]
struct BaseJudged {
    conversation: String,
    question: String,
    #[serde(default)]
    correct: Option<bool>,
}

pub struct Args<'a> {
    pub report: &'a Path,
    pub protocol: Protocol,
    /// Answers each question, and grades it too unless `judge_command` is set
    pub command: &'a str,
    /// Grades the answers, for a harness that grades with another model than it answers with
    pub judge_command: Option<&'a str>,
    pub out: Option<&'a Path>,
    pub cache: Option<&'a Path>,
    /// brain's state folder, where replies are kept across runs and reports when `cache` is unset
    pub state: Option<&'a Path>,
    pub all: bool,
    pub jobs: usize,
    /// Answer from the hits as the MCP `search` tool serves them, not from their whole chunks
    pub served: bool,
    /// Show compact hits, let the reader open up to two, and answer from what `get` returns
    pub two_step: bool,
    /// Let the reader search again or get a range from a running brain before it answers
    pub search_loop: Option<Loop<'a>>,
    pub part: Part,
    /// The verdicts file of an earlier run, which the wins and losses are counted against
    pub base: Option<&'a Path>,
    /// Where the run's debug log goes: one line per question with each call's time and cache use
    pub debug: Option<&'a Path>,
}

/// One agent call of a question
#[derive(Debug, Clone, Copy, Serialize)]
struct Step {
    ms: u64,
    /// The reply came from the cache, so no agent ran
    cached: bool,
}

#[derive(Debug, Default, Clone, Serialize)]
struct Steps {
    /// The two-step mode's first call, which names the hits to open
    pick: Option<Step>,
    /// The loop mode's reader calls, the answer included
    reads: Vec<Step>,
    answer: Option<Step>,
    grade: Option<Step>,
}

pub fn run(args: &Args<'_>) -> Result<Verdicts> {
    let text = fs::read_to_string(args.report)
        .with_context(|| format!("read {}", args.report.display()))?;
    let report: Report = serde_json::from_str(&text)
        .with_context(|| format!("parse {} as a locomo report", args.report.display()))?;
    for (on, flag) in [
        (args.two_step, "--two-step"),
        (args.search_loop.is_some(), "--loop"),
    ] {
        if on && args.protocol != Protocol::Brain {
            bail!(
                "{flag} answers with brain's prompts, so it takes no --protocol {}",
                args.protocol.name()
            );
        }
    }
    if args.two_step && args.search_loop.is_some() {
        bail!("--two-step and --loop are two modes, pick one");
    }
    if args
        .search_loop
        .as_ref()
        .is_some_and(|looped| looped.steps == 0)
    {
        bail!("--steps must be at least 1");
    }

    check_dataset(args.protocol, report.dataset.as_deref(), args.report)?;
    let loaded = report.load.as_ref().map(|load| load.loaded);
    let in_part: Vec<Case> = report
        .answers
        .into_iter()
        .filter(|case| args.part.keeps(&case.conversation, &case.question))
        .collect();
    let questions = sample(in_part, if args.all { usize::MAX } else { PER_CATEGORY });
    let served = args.served || args.two_step || args.search_loop.is_some();
    if served
        && questions
            .iter()
            .any(|question| question.hits.iter().any(|hit| hit.served.is_none()))
    {
        bail!(
            "{} has hits without their served form, rerun brain eval locomo",
            args.report.display()
        );
    }
    if args.two_step {
        check_opened(&questions, &report.opened, args.report)?;
    }
    check_questions(args.protocol, &questions, args.report)?;
    let cache = cache_dir(args.cache, args.state, args.report);
    fs::create_dir_all(&cache).with_context(|| format!("create {}", cache.display()))?;
    let judge_command = args.judge_command.unwrap_or(args.command);
    let caller = Caller {
        protocol: args.protocol,
        command: args.command,
        judge_command,
        cache,
        context: if served {
            Context::Served
        } else {
            Context::Chunks
        },
        opened: args.two_step.then_some(&report.opened),
        search_loop: args.search_loop.as_ref(),
        project: if report.dataset.as_deref() == Some(LONGMEMEVAL_SHA256) {
            longmemeval::project
        } else {
            locomo::project
        },
    };

    let next = AtomicUsize::new(0);
    let done = Mutex::new(Vec::with_capacity(questions.len()));
    // A server that fails ends the run, since every later question would fail the same way
    let stopped = AtomicBool::new(false);
    let failed: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    thread::scope(|scope| {
        for _ in 0..args.jobs.max(1) {
            scope.spawn(|| {
                while !stopped.load(Ordering::Relaxed) {
                    let at = next.fetch_add(1, Ordering::Relaxed);
                    let Some(question) = questions.get(at) else {
                        break;
                    };
                    match caller.judge(question) {
                        Ok((judged, steps)) => {
                            if let Ok(mut done) = done.lock() {
                                done.push((at, judged, steps));
                            }
                        }
                        Err(err) => {
                            stopped.store(true, Ordering::Relaxed);
                            if let Ok(mut failed) = failed.lock() {
                                failed.get_or_insert(err);
                            }
                        }
                    }
                }
            });
        }
    });
    if let Some(err) = failed.into_inner().ok().flatten() {
        return Err(err.context("the brain the loop searches failed, so the run stopped"));
    }
    let mut done = done.into_inner().unwrap_or_default();
    done.sort_by_key(|(at, _, _)| *at);
    if let Some(path) = args.debug {
        write_debug(path, args, &done)?;
    }
    let questions: Vec<Judged> = done.into_iter().map(|(_, judged, _)| judged).collect();

    let mut by_category: BTreeMap<String, Vec<&Judged>> = BTreeMap::new();
    for judged in &questions {
        // LongMemEval's own tables are by question type
        let category = match &judged.kind {
            Some(kind) if args.protocol == Protocol::LongMemEval => kind.clone(),
            _ => judged.category.to_string(),
        };
        by_category.entry(category).or_default().push(judged);
        by_category
            .entry("all".to_string())
            .or_default()
            .push(judged);
    }
    let scores = by_category
        .into_iter()
        .map(|(category, judged)| score(category, &judged))
        .collect();
    let changes = args
        .base
        .map(|base| changes_against(base, &questions))
        .transpose()?;
    let (changes, base_loaded) = match changes {
        Some((changes, base_loaded)) => (Some(changes), Some(base_loaded)),
        None => (None, None),
    };
    if let Some(warning) = load_warning(&[("this run", loaded), ("the base run", base_loaded)]) {
        eprintln!("{warning}");
    }
    let verdicts = Verdicts {
        protocol: args.protocol.name(),
        command: args.command.to_string(),
        judge_command: judge_command.to_string(),
        two_step: args.two_step,
        search_loop: args.search_loop.as_ref().map(|looped| looped.steps),
        abstention_left_out: report
            .abstention
            .filter(|left_out| args.protocol == Protocol::LongMemEval && *left_out > 0),
        scores,
        changes,
        loaded: loaded == Some(true),
        questions,
    };
    if let Some(out) = args.out {
        atomic_write(out, &serde_json::to_vec_pretty(&verdicts)?)?;
    }
    Ok(verdicts)
}

/// The debug log of a judge run: a header, each question with its two calls, and the totals
fn write_debug(path: &Path, args: &Args<'_>, done: &[(usize, Judged, Steps)]) -> Result<()> {
    let mut file = create(path)?;
    write_line(
        &mut file,
        &serde_json::json!({
            "kind": "header",
            "set": "judge",
            "ran_at": clock::now_utc(),
            "commit": commit(),
            "version": env!("CARGO_PKG_VERSION"),
            "report": args.report,
            "protocol": args.protocol.name(),
            "command": args.command,
            "judge_command": args.judge_command.unwrap_or(args.command),
            "served": args.served,
            "two_step": args.two_step,
            "loop": args.search_loop.as_ref().map(|looped| serde_json::json!({
                "url": looped.url,
                "steps": looped.steps,
            })),
            "jobs": args.jobs,
        }),
    )?;
    let (mut calls, mut cached, mut failed) = (0, 0, 0);
    for (_, judged, steps) in done {
        for step in [steps.pick, steps.answer, steps.grade]
            .into_iter()
            .flatten()
            .chain(steps.reads.iter().copied())
        {
            calls += 1;
            cached += usize::from(step.cached);
        }
        failed += usize::from(judged.correct.is_none());
        write_line(
            &mut file,
            &serde_json::json!({
                "kind": "question",
                "conversation": judged.conversation,
                "question": judged.question,
                "category": judged.category,
                "correct": judged.correct,
                "context_tokens": judged.context_tokens,
                "error": judged.error,
                "opened": judged.opened,
                "pick": steps.pick,
                "reads": steps.reads,
                "searches": judged.searches,
                "gets": judged.gets,
                "answer": steps.answer,
                "grade": steps.grade,
            }),
        )?;
    }
    write_line(
        &mut file,
        &serde_json::json!({
            "kind": "footer",
            "questions": done.len(),
            "failed": failed,
            "calls": calls,
            "cached": cached,
        }),
    )?;
    file.flush().context("write the debug log")
}

/// Wins and losses of `questions` against the verdicts file at `base`, matched by conversation and
/// question. A question missing on either side or with a failed call counts in neither
fn changes_against(base: &Path, questions: &[Judged]) -> Result<(Changes, bool)> {
    let text = fs::read_to_string(base).with_context(|| format!("read {}", base.display()))?;
    let base: BaseVerdicts = serde_json::from_str(&text)
        .with_context(|| format!("parse {} as judge verdicts", base.display()))?;
    let before: HashMap<(&str, &str), bool> = base
        .questions
        .iter()
        .filter_map(|judged| {
            Some((
                (judged.conversation.as_str(), judged.question.as_str()),
                judged.correct?,
            ))
        })
        .collect();
    let mut changes = Changes::default();
    for judged in questions {
        let key = (judged.conversation.as_str(), judged.question.as_str());
        if let (Some(before), Some(after)) = (before.get(&key), judged.correct) {
            changes.record(judged.category, Grade::from(*before), Grade::from(after));
        }
    }
    Ok((changes, base.loaded))
}

/// A report of the other dataset is an error that names the protocol that fits it
fn check_dataset(protocol: Protocol, dataset: Option<&str>, report: &Path) -> Result<()> {
    match (protocol, dataset) {
        (Protocol::LongMemEval, Some(LOCOMO_SHA256)) => bail!(
            "{} is a LoCoMo report, and --protocol longmemeval holds LongMemEval's prompts. Use --protocol brain",
            report.display()
        ),
        _ => Ok(()),
    }
}

/// Fails before any call when a question lacks what the protocol's prompts are filled with
fn check_questions(protocol: Protocol, questions: &[Case], report: &Path) -> Result<()> {
    let report = report.display();
    for question in questions {
        match protocol {
            Protocol::Brain => {}
            Protocol::LongMemEval => {
                for (field, value) in [
                    ("kind", &question.kind),
                    ("question_date", &question.question_date),
                ] {
                    if value.is_none() {
                        bail!(
                            "{report} has no `{field}` on question {}, which --protocol longmemeval needs. Rerun brain eval longmemeval to write it",
                            question.conversation
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

/// Fails before any call when the two-step mode lacks a session to open
fn check_opened(questions: &[Case], opened: &HashMap<String, String>, report: &Path) -> Result<()> {
    let missing = questions
        .iter()
        .flat_map(|question| &question.hits)
        .find(|hit| !opened.contains_key(&hit.path));
    if let Some(hit) = missing {
        bail!(
            "{} has no opened session for {}, rerun brain eval locomo to write what get returns",
            report.display(),
            hit.path
        );
    }

    Ok(())
}

/// The first `per_category` answerable questions of each category in the order of their hash, the
/// same set on every run of one report
fn sample(questions: Vec<Case>, per_category: usize) -> Vec<Case> {
    let mut keyed: Vec<(String, Case)> = questions
        .into_iter()
        .filter(|question| question.answer.is_some())
        .map(|question| {
            (
                hash(&[&question.conversation, &question.question]),
                question,
            )
        })
        .collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    let mut taken: BTreeMap<u8, usize> = BTreeMap::new();
    keyed
        .into_iter()
        .filter_map(|(_, question)| {
            let count = taken.entry(question.category).or_default();
            *count += 1;
            (*count <= per_category).then_some(question)
        })
        .collect()
}

/// `--cache`, else `judge-cache` in the state folder, else beside the report. The state folder
/// outlives a scratch folder, and the key holds the command, so each model keeps its own replies
fn cache_dir(cache: Option<&Path>, state: Option<&Path>, report: &Path) -> PathBuf {
    match (cache, state) {
        (Some(cache), _) => cache.to_path_buf(),
        (None, Some(state)) => state.join("judge-cache"),
        (None, None) => report.with_extension("cache"),
    }
}

/// What the answer reads of each hit
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Context {
    Chunks,
    Served,
}

/// The hits as the MCP `search` tool serves them, which the context tokens count
fn served(hits: &[Hit]) -> String {
    let json: Vec<&str> = hits
        .iter()
        .filter_map(|hit| hit.served.as_deref())
        .collect();
    format!("[{}]\n\n", json.join(","))
}

/// A served hit without its `score` and `id`. Both change between two runs that serve the same
/// text, and a prompt that held them missed the whole cache when only the scores moved
fn without_run_fields(served: &str) -> String {
    match serde_json::from_str::<Value>(served) {
        Ok(Value::Object(mut hit)) => {
            hit.shift_remove("score");
            hit.shift_remove("id");
            Value::Object(hit).to_string()
        }
        _ => served.to_string(),
    }
}

fn excerpts(hits: &[Hit], context: Context) -> String {
    if context == Context::Served {
        let json: Vec<String> = hits
            .iter()
            .filter_map(|hit| hit.served.as_deref())
            .map(without_run_fields)
            .collect();
        return format!("[{}]\n\n", json.join(","));
    }
    let mut out = String::new();
    for hit in hits {
        let _ = write!(out, "### {}\n\n{}\n\n", hit.title, hit.text.trim());
    }
    out
}

/// What the search tool tells the agent that calls it, which an agent reads beside its output
fn search_read() -> String {
    format!("The search tool tells the agent that calls it: {SEARCH_DESCRIPTION}")
}

/// What the search and get tools tell the agent, for the two-step mode
fn tools_read() -> String {
    format!(
        "{}\nThe get tool tells it: {GET_DESCRIPTION}",
        search_read()
    )
}

fn answer_prompt(question: &Case, context: Context) -> String {
    let tools = match context {
        Context::Served => format!("{}\n\n", search_read()),
        Context::Chunks => String::new(),
    };
    format!(
        "{ANSWER_PROMPT}\n\n{tools}Excerpts:\n\n{}Case: {}",
        excerpts(&question.hits, context),
        question.question
    )
}

/// The first line of a snippet, cut at a word to about `COMPACT_LINE` characters
fn one_line(snippet: &str) -> String {
    let line = snippet
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    if line.chars().count() <= COMPACT_LINE {
        return line.to_string();
    }

    let cut: String = line.chars().take(COMPACT_LINE).collect();
    let cut = cut.rsplit_once(' ').map_or(cut.as_str(), |(head, _)| head);
    format!("{cut}...")
}

/// A served hit in the compact form: its rank as the id to name, its title, its date and one line
/// of its snippet. The rank stands in for the id, which changes between two runs that serve the
/// same hits, and plain text saves the dozen tokens of JSON keys a hit
fn compact(rank: usize, served: &str) -> String {
    let hit: Value = serde_json::from_str(served).unwrap_or(Value::Null);
    let field = |key: &str| hit.get(key).and_then(Value::as_str).unwrap_or_default();
    let date = match field("date") {
        "" => String::new(),
        date => format!(", {date}"),
    };
    format!(
        "[{rank}] {}{date}: {}",
        field("title"),
        one_line(field("snippet"))
    )
}

/// The hits as the two-step mode's search serves them, which its search tokens count
fn compact_hits(hits: &[Hit]) -> String {
    let mut out = String::new();
    for (at, hit) in hits.iter().enumerate() {
        if let Some(served) = hit.served.as_deref() {
            let _ = writeln!(out, "{}", compact(at + 1, served));
        }
    }
    out.push('\n');
    out
}

fn pick_prompt(question: &Case) -> String {
    format!(
        "{PICK_PROMPT}\n\n{}\n\nSearch results:\n\n{}Question: {}",
        tools_read(),
        compact_hits(&question.hits),
        question.question
    )
}

/// The ranks a pick reply names, in its order, at most `OPEN_MAX` and each at most once
fn picked(reply: &str, hits: usize) -> Vec<usize> {
    let mut picked = Vec::new();
    for word in reply.split(|c: char| !c.is_ascii_digit()) {
        if picked.len() == OPEN_MAX {
            break;
        }

        if let Ok(rank) = word.parse::<usize>()
            && (1..=hits).contains(&rank)
            && !picked.contains(&rank)
        {
            picked.push(rank);
        }
    }
    picked
}

fn opened_prompt(question: &Case, opened: &[&str]) -> String {
    format!(
        "{ANSWER_PROMPT}\n\n{}\n\nSearch results:\n\n{}Opened:\n\n{}\n\nQuestion: {}",
        tools_read(),
        compact_hits(&question.hits),
        opened.join("\n\n"),
        question.question
    )
}

fn grade_prompt(question: &str, gold: &str, answer: &str) -> String {
    format!(
        "{GRADE_PROMPT}\n\nQuestion: {question}\nGold answer: {gold}\nAnswer: {answer}\n\nReply with one word: CORRECT or WRONG."
    )
}

/// The name of a reply in the cache. A reference protocol's key holds its name, so two protocols
/// never share a reply, and brain's key stays as it was, so the replies of earlier runs still count
fn cache_key(protocol: Protocol, command: &str, prompt: &str) -> String {
    if protocol == Protocol::Brain {
        hash(&[command, prompt])
    } else {
        hash(&[command, protocol.name(), prompt])
    }
}

/// `None` when the reply holds neither word
pub(super) fn verdict(reply: &str) -> Option<bool> {
    let upper = reply.to_uppercase();
    let words: Vec<&str> = upper
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|word| !word.is_empty())
        .collect();
    words.iter().rev().find_map(|word| match *word {
        "CORRECT" => Some(true),
        "WRONG" | "INCORRECT" => Some(false),
        _ => None,
    })
}

struct Caller<'a> {
    protocol: Protocol,
    command: &'a str,
    judge_command: &'a str,
    cache: PathBuf,
    context: Context,
    /// What `get` returns by path, in the two-step mode only
    opened: Option<&'a HashMap<String, String>>,
    search_loop: Option<&'a Loop<'a>>,
    /// The project a question's later searches filter on, so each searches only its own sessions
    project: fn(&str) -> String,
}

/// What the answer call of a question is sent
struct Reading {
    prompt: String,
    /// cl100k tokens of the hits as the prompt shows them
    context_tokens: usize,
}

impl Caller<'_> {
    /// What a hit shows the reader: the JSON the `search` tool serves, or the whole chunk
    fn shown<'h>(&self, hit: &'h Hit) -> &'h str {
        match (&hit.served, self.context) {
            (Some(served), Context::Served) => served,
            _ => hit.text.trim(),
        }
    }

    fn reading(&self, question: &Case) -> Result<Reading> {
        match self.protocol {
            Protocol::Brain => Ok(Reading {
                prompt: answer_prompt(question, self.context),
                // The tokens count the hits as they are served, with the score and id the prompt drops
                context_tokens: chunk::count_tokens(&match self.context {
                    Context::Served => served(&question.hits),
                    Context::Chunks => excerpts(&question.hits, self.context),
                }),
            }),
            Protocol::LongMemEval => {
                let sessions: Vec<(&str, &str)> = question
                    .hits
                    .iter()
                    .map(|hit| (title_date(&hit.title), self.shown(hit)))
                    .collect();
                let history = longmemeval_history(&sessions);
                let date = question
                    .question_date
                    .as_deref()
                    .context("the question has no question_date")?;
                Ok(Reading {
                    prompt: longmemeval_answer(&history, date, &question.question),
                    context_tokens: chunk::count_tokens(&history),
                })
            }
        }
    }

    fn grade_prompt(&self, question: &Case, gold: &str, answer: &str) -> Result<String> {
        match self.protocol {
            Protocol::Brain => Ok(grade_prompt(&question.question, gold, answer)),
            Protocol::LongMemEval => longmemeval_grade(
                question.kind.as_deref().unwrap_or_default(),
                &question.conversation,
                &question.question,
                gold,
                answer,
            ),
        }
    }

    /// `None` when the reply holds no grade, which counts as a failed call and never as wrong
    fn graded(&self, reply: &str) -> Option<bool> {
        match self.protocol {
            Protocol::Brain => verdict(reply),
            Protocol::LongMemEval => Some(longmemeval_label(reply)),
        }
    }

    /// `Err` only when the running brain of the loop mode failed, which ends the run
    fn judge(&self, question: &Case) -> Result<(Judged, Steps)> {
        let mut steps = Steps::default();
        let mut judged = Judged {
            conversation: question.conversation.clone(),
            question: question.question.clone(),
            gold: question.answer.clone().unwrap_or_default(),
            category: question.category,
            kind: question.kind.clone(),
            answer: None,
            refused: false,
            correct: None,
            context_tokens: 0,
            opened: None,
            opened_right: None,
            search_tokens: None,
            open_tokens: None,
            steps: None,
            searches: None,
            gets: None,
            wall_ms: None,
            error: None,
        };
        if let Some(search_loop) = self.search_loop {
            let answer = match self.read_loop(question, search_loop) {
                Ok(looped) => {
                    judged.context_tokens = looped.tokens;
                    judged.steps = Some(looped.steps);
                    judged.searches = Some(looped.searches);
                    judged.gets = Some(looped.gets);
                    judged.wall_ms = Some(looped.wall_ms);
                    steps.reads = looped.calls;
                    looped.answer
                }
                Err(Stop::Server(err)) => return Err(err),
                Err(Stop::Reader(err)) => {
                    judged.error = Some(format!("answer: {err:#}"));
                    return Ok((judged, steps));
                }
            };
            let Some(answer) = answer else {
                // Every step went to calls, so the reader gave no answer, which is a refusal
                judged.refused = true;
                judged.correct = Some(false);
                return Ok((judged, steps));
            };
            return Ok(self.grade(question, &answer, judged, steps));
        }
        let reading = match self.opened {
            Some(opened) => self.open(question, opened, &mut judged, &mut steps),
            None => self.reading(question),
        };
        let reading = match reading {
            Ok(reading) => reading,
            Err(err) => {
                judged.error = Some(format!("answer prompt: {err:#}"));
                return Ok((judged, steps));
            }
        };
        judged.context_tokens = reading.context_tokens;
        let answer = match self.ask(self.command, &reading.prompt) {
            Ok((answer, step)) => {
                steps.answer = Some(step);
                answer
            }
            Err(err) => {
                judged.error = Some(format!("answer: {err:#}"));
                return Ok((judged, steps));
            }
        };
        Ok(self.grade(question, &answer, judged, steps))
    }

    /// Grades `answer` and fills in the rest of `judged`
    fn grade(
        &self,
        question: &Case,
        answer: &str,
        mut judged: Judged,
        mut steps: Steps,
    ) -> (Judged, Steps) {
        judged.refused = refuses(answer);
        judged.answer = Some(answer.to_string());
        let asked = self
            .grade_prompt(question, &judged.gold, answer)
            .and_then(|prompt| self.ask(self.judge_command, &prompt));
        match asked {
            Ok((reply, step)) => {
                steps.grade = Some(step);
                match self.graded(&reply) {
                    Some(correct) => judged.correct = Some(correct),
                    None => judged.error = Some(format!("grade without a verdict: {reply}")),
                }
            }
            Err(err) => judged.error = Some(format!("grade: {err:#}")),
        }
        (judged, steps)
    }

    /// The two-step mode's first call: the reader names up to two compact hits, and the answer
    /// reads what `get` returns for each
    fn open(
        &self,
        question: &Case,
        opened: &HashMap<String, String>,
        judged: &mut Judged,
        steps: &mut Steps,
    ) -> Result<Reading> {
        let (reply, step) = self
            .ask(self.command, &pick_prompt(question))
            .context("pick")?;
        steps.pick = Some(step);
        let mut paths: Vec<&str> = Vec::new();
        for rank in picked(&reply, question.hits.len()) {
            let Some(hit) = question.hits.get(rank - 1) else {
                continue;
            };
            if !paths.contains(&hit.path.as_str()) {
                paths.push(&hit.path);
            }
        }
        let notes: Vec<&str> = paths
            .iter()
            .filter_map(|path| opened.get(*path).map(String::as_str))
            .collect();
        let wanted: Vec<String> = question
            .evidence
            .iter()
            .filter_map(|id| session_of(&question.conversation, id))
            .collect();
        judged.opened_right = (!wanted.is_empty()).then(|| {
            paths.iter().any(|path| {
                wanted
                    .iter()
                    .any(|session| path.ends_with(&format!("/{session}.md")))
            })
        });
        let search_tokens = chunk::count_tokens(&compact_hits(&question.hits));
        let open_tokens = notes.iter().map(|note| chunk::count_tokens(note)).sum();
        judged.search_tokens = Some(search_tokens);
        judged.open_tokens = Some(open_tokens);
        judged.opened = Some(paths.iter().map(|path| (*path).to_string()).collect());
        Ok(Reading {
            prompt: opened_prompt(question, &notes),
            context_tokens: search_tokens + open_tokens,
        })
    }

    /// `command`'s reply to `prompt`, from the cache when this command answered it before
    fn ask(&self, command: &str, prompt: &str) -> Result<(String, Step)> {
        let started = Instant::now();
        let step = |cached: Cached| Step {
            ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            cached: cached == Cached::Yes,
        };
        let path = self.cache.join(cache_key(self.protocol, command, prompt));
        if let Ok(reply) = fs::read_to_string(&path) {
            return Ok((reply, step(Cached::Yes)));
        }

        let reply = call(command, prompt, &path)?;
        Ok((reply, step(Cached::No)))
    }
}

/// Runs `command` with `prompt` as its last argument and keeps the reply at `path`
pub(super) fn call(command: &str, prompt: &str, path: &Path) -> Result<String> {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(format!("{command} \"$1\""))
        .arg("sh")
        .arg(prompt);
    let ran = run_for(cmd, CALL_TIMEOUT)?;
    match ran.status {
        Some(status) if status.success() => {}
        Some(status) => bail!("{command} exited with {status}: {}", ran.stderr.trim()),
        None => bail!("{command} ran past {}s", CALL_TIMEOUT.as_secs()),
    }
    let reply = ran.stdout.trim().to_string();
    if reply.is_empty() {
        bail!("{command} replied with nothing");
    }

    atomic_write(path, reply.as_bytes())?;
    Ok(reply)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cached {
    Yes,
    No,
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "counts of questions and tokens are far below 2^52, so they convert to f64 exactly"
)]
fn score(category: String, judged: &[&Judged]) -> Score {
    let graded: Vec<bool> = judged.iter().filter_map(|judged| judged.correct).collect();
    let right = graded.iter().filter(|correct| **correct).count();
    let n = judged.len().max(1) as f64;
    let answered = judged
        .iter()
        .filter(|judged| judged.answer.is_some() || judged.refused)
        .count();
    let refused = judged.iter().filter(|judged| judged.refused).count();
    let mean = |value: &dyn Fn(&Judged) -> Option<f64>| {
        let values: Vec<f64> = judged.iter().filter_map(|judged| value(judged)).collect();
        (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
    };
    Score {
        category,
        judged: graded.len(),
        failed: judged.len() - graded.len(),
        accuracy: right as f64 / graded.len().max(1) as f64,
        refused: refused as f64 / answered.max(1) as f64,
        context_tokens: judged
            .iter()
            .map(|judged| judged.context_tokens as f64)
            .sum::<f64>()
            / n,
        opened_right: mean(&|judged| judged.opened_right.map(f64::from)),
        search_tokens: mean(&|judged| judged.search_tokens.map(|tokens| tokens as f64)),
        open_tokens: mean(&|judged| judged.open_tokens.map(|tokens| tokens as f64)),
        steps: mean(&|judged| judged.steps.map(|steps| steps as f64)),
        searches: mean(&|judged| judged.searches.map(|searches| searches as f64)),
        wall_ms: mean(&|judged| judged.wall_ms.map(|ms| ms as f64)),
    }
}

/// The scores under the protocol and the commands that produced them, since a score compares only
/// with one from the same prompts, the same reader and the same judge
pub fn table(verdicts: &Verdicts) -> String {
    let mut out = format!("protocol: {}\n", verdicts.protocol);
    if verdicts.command == verdicts.judge_command {
        let _ = writeln!(out, "reader and judge: {}", verdicts.command);
    } else {
        let _ = writeln!(out, "reader: {}", verdicts.command);
        let _ = writeln!(out, "judge: {}", verdicts.judge_command);
    }
    if verdicts.two_step {
        out.push_str("mode: two steps, compact hits then up to two opened\n");
    }
    if let Some(steps) = verdicts.search_loop {
        let _ = writeln!(
            out,
            "mode: loop, served hits then up to {steps} reader calls that search or get"
        );
    }
    let width = verdicts
        .scores
        .iter()
        .map(|score| score.category.len())
        .max()
        .unwrap_or(0)
        .max(8);
    let _ = write!(
        out,
        "{:<width$}  judged  failed  accuracy  refused  context_tokens",
        "category"
    );
    if verdicts.two_step {
        out.push_str("  opened_right  search_tokens  open_tokens");
    }
    if verdicts.search_loop.is_some() {
        out.push_str("  steps  searches  wall_ms");
    }
    out.push('\n');
    for score in &verdicts.scores {
        let _ = write!(
            out,
            "{:<width$}  {:>6}  {:>6}  {:>8.3}  {:>7.3}  {:>14.0}",
            score.category,
            score.judged,
            score.failed,
            score.accuracy,
            score.refused,
            score.context_tokens
        );
        if verdicts.two_step {
            let _ = write!(
                out,
                "  {:>12.3}  {:>13.0}  {:>11.0}",
                score.opened_right.unwrap_or_default(),
                score.search_tokens.unwrap_or_default(),
                score.open_tokens.unwrap_or_default()
            );
        }
        if verdicts.search_loop.is_some() {
            let _ = write!(
                out,
                "  {:>5.2}  {:>8.2}  {:>7.0}",
                score.steps.unwrap_or_default(),
                score.searches.unwrap_or_default(),
                score.wall_ms.unwrap_or_default()
            );
        }
        out.push('\n');
    }
    if let Some(left_out) = verdicts.abstention_left_out {
        let _ = writeln!(
            out,
            "abstention: {left_out} questions are not in the report, and LongMemEval's own score counts them"
        );
    }
    if let Some(changes) = &verdicts.changes {
        out.push_str(&changes.table());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::protocol::{
        LONGMEMEVAL_ANSWER, LONGMEMEVAL_GRADE, LONGMEMEVAL_GRADE_ABSTENTION,
        LONGMEMEVAL_GRADE_TEMPORAL, LONGMEMEVAL_SHA256,
    };

    fn question(conversation: &str, text: &str, category: u8) -> Case {
        Case {
            conversation: conversation.into(),
            question: text.into(),
            answer: Some("7 May 2023".into()),
            category,
            kind: None,
            question_date: None,
            evidence: Vec::new(),
            hits: vec![Hit {
                path: String::new(),
                title: "Caroline and Melanie, session 1, 1:56 pm on 8 May, 2023".into(),
                text: "Caroline (D1:3): I went to the support group yesterday.".into(),
                served: None,
            }],
        }
    }

    #[test]
    fn the_verdict_is_the_last_grade_word_and_incorrect_is_wrong() {
        assert_eq!(verdict("CORRECT"), Some(true));
        assert_eq!(verdict("correct."), Some(true));
        assert_eq!(verdict("INCORRECT"), Some(false));
        assert_eq!(verdict("It is not CORRECT, so: WRONG"), Some(false));
        assert_eq!(verdict("I cannot tell"), None);
    }

    #[test]
    fn the_sample_is_the_same_set_whatever_the_order_and_caps_each_category() {
        let all = |reverse: bool| {
            let mut questions: Vec<Case> = (0..10)
                .map(|i| question("conv-1", &format!("q{i}"), 1 + (i % 2)))
                .collect();
            if reverse {
                questions.reverse();
            }
            let mut picked: Vec<String> = sample(questions, 3)
                .into_iter()
                .map(|question| question.question)
                .collect();
            picked.sort();
            picked
        };
        assert_eq!(all(false), all(true));
        assert_eq!(all(false).len(), 6);
    }

    #[test]
    fn a_question_is_answered_and_graded_once_then_read_from_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let calls = dir.path().join("calls");
        // Answers with the session date when asked a question, grades CORRECT when asked to grade
        let script = dir.path().join("agent.sh");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho x >> {calls}\ncase \"$1\" in\n  *'Gold answer'*) echo CORRECT ;;\n  *'8 May, 2023'*) echo '7 May 2023' ;;\n  *) echo unknown ;;\nesac\n",
                calls = calls.display()
            ),
        )
        .unwrap();
        let report = dir.path().join("report.json");
        fs::write(
            &report,
            serde_json::json!({"answers": [{
                "conversation": "conv-26",
                "question": "When did Caroline go to the support group?",
                "answer": "7 May 2023",
                "category": 2,
                "hits": [{"title": "Caroline and Melanie, session 1, 1:56 pm on 8 May, 2023", "text": "Caroline (D1:3): I went yesterday."}],
            }], "load": {"loaded": true}})
            .to_string(),
        )
        .unwrap();
        let command = format!("sh {}", script.display());
        let debug = dir.path().join("judge.debug.jsonl");
        let args = Args {
            report: &report,
            protocol: Protocol::Brain,
            command: &command,
            judge_command: None,
            out: None,
            cache: None,
            state: None,
            all: false,
            jobs: 2,
            served: false,
            two_step: false,
            search_loop: None,
            part: Part::All,
            base: None,
            debug: Some(&debug),
        };
        let first = run(&args).unwrap();
        assert_eq!(first.questions[0].answer.as_deref(), Some("7 May 2023"));
        assert_eq!(first.questions[0].correct, Some(true));
        assert!(first.questions[0].context_tokens > 0);
        assert!(first.loaded, "the verdicts carry the report's loaded mark");
        let all = first
            .scores
            .iter()
            .find(|score| score.category == "all")
            .unwrap();
        assert!((all.accuracy - 1.0).abs() < f64::EPSILON);

        let lines = |path: &Path| -> Vec<serde_json::Value> {
            fs::read_to_string(path)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        };
        let log = lines(&debug);
        assert_eq!(log.len(), 3, "a header, the question and a footer: {log:?}");
        assert_eq!(log[0]["kind"], "header");
        assert_eq!(log[1]["answer"]["cached"], false, "{log:?}");
        assert_eq!(log[2]["calls"], 2, "{log:?}");

        run(&args).unwrap();
        assert_eq!(fs::read_to_string(&calls).unwrap().lines().count(), 2);
        let log = lines(&debug);
        assert_eq!(log[1]["grade"]["cached"], true, "{log:?}");
        assert_eq!(log[2]["cached"], 2, "{log:?}");
    }

    #[test]
    fn served_answers_from_the_search_json_and_needs_it_in_the_report() {
        let dir = tempfile::tempdir().unwrap();
        // Knows the answer only when the prompt holds the served snippet, not the whole chunk
        let script = dir.path().join("agent.sh");
        fs::write(
            &script,
            "#!/bin/sh\ncase \"$1\" in\n  *'Gold answer'*) echo CORRECT ;;\n  *'\"snippet\":\"the [kayak]'*) echo kayak ;;\n  *) echo unknown ;;\nesac\n",
        )
        .unwrap();
        let served = serde_json::json!({"title": "s1", "snippet": "the [kayak] trip"}).to_string();
        let case = |served: Option<&str>| {
            serde_json::json!({"answers": [{
                "conversation": "conv-1",
                "question": "What boat?",
                "answer": "kayak",
                "category": 4,
                "hits": [{"title": "s1", "text": "a long chunk about a kayak trip", "served": served}],
            }]})
            .to_string()
        };
        let report = dir.path().join("report.json");
        fs::write(&report, case(Some(&served))).unwrap();
        let command = format!("sh {}", script.display());
        let args = |served| Args {
            report: &report,
            protocol: Protocol::Brain,
            command: &command,
            judge_command: None,
            out: None,
            cache: None,
            state: None,
            all: true,
            jobs: 1,
            served,
            two_step: false,
            search_loop: None,
            part: Part::All,
            base: None,
            debug: None,
        };
        let verdicts = run(&args(true)).unwrap();
        assert_eq!(verdicts.questions[0].answer.as_deref(), Some("kayak"));
        assert_eq!(
            verdicts.questions[0].context_tokens,
            chunk::count_tokens(&format!("[{served}]\n\n"))
        );
        assert_eq!(
            run(&args(false)).unwrap().questions[0].answer.as_deref(),
            Some("unknown")
        );

        fs::write(&report, case(None)).unwrap();
        let err = run(&args(true)).unwrap_err();
        assert!(err.to_string().contains("served form"), "{err:#}");
    }

    #[test]
    fn hits_that_serve_the_same_text_with_other_scores_and_ids_reuse_the_cached_replies() {
        let dir = tempfile::tempdir().unwrap();
        let calls = dir.path().join("calls");
        let script = dir.path().join("agent.sh");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho call >> {}\ncase \"$1\" in\n  *'Gold answer'*) echo CORRECT ;;\n  *) echo kayak ;;\nesac\n",
                calls.display()
            ),
        )
        .unwrap();
        let case = |id: &str, score: f64| {
            let served = serde_json::json!({
                "id": id,
                "title": "s1",
                "snippet": "the kayak trip",
                "score": score,
                "date": "2023-05-08",
                "evidence": {"after": {"role": "assistant", "text": "in May"}},
            })
            .to_string();
            let report = serde_json::json!({"answers": [{
                "conversation": "conv-1",
                "question": "What boat?",
                "answer": "kayak",
                "category": 4,
                "hits": [{"title": "s1", "text": "a chunk", "served": served}],
            }]});
            (served, report.to_string())
        };
        let report = dir.path().join("report.json");
        let cache = dir.path().join("cache");
        let command = format!("sh {}", script.display());
        let args = Args {
            report: &report,
            protocol: Protocol::Brain,
            command: &command,
            judge_command: None,
            out: None,
            cache: Some(&cache),
            state: None,
            all: true,
            jobs: 1,
            served: true,
            two_step: false,
            search_loop: None,
            part: Part::All,
            base: None,
            debug: None,
        };
        let (served, text) = case("index:7", 0.812);
        fs::write(&report, text).unwrap();
        let first = run(&args).unwrap();
        assert_eq!(fs::read_to_string(&calls).unwrap().lines().count(), 2);
        // The tokens are those of the hit as it is served, with its score and id
        assert_eq!(
            first.questions[0].context_tokens,
            chunk::count_tokens(&format!("[{served}]\n\n"))
        );
        let prompt = excerpts(
            &[Hit {
                path: String::new(),
                title: "s1".into(),
                text: "a chunk".into(),
                served: Some(served),
            }],
            Context::Served,
        );
        assert_eq!(
            prompt,
            "[{\"title\":\"s1\",\"snippet\":\"the kayak trip\",\"date\":\"2023-05-08\",\"evidence\":{\"after\":{\"role\":\"assistant\",\"text\":\"in May\"}}}]\n\n"
        );

        fs::write(&report, case("index:31", 0.455).1).unwrap();
        let second = run(&args).unwrap();
        assert_eq!(second.questions[0].correct, Some(true));
        assert_eq!(fs::read_to_string(&calls).unwrap().lines().count(), 2);
    }

    #[test]
    fn replies_live_in_the_state_folder_unless_a_cache_is_named() {
        let report = Path::new("/tmp/run/report.json");
        let state = Path::new("/home/me/.local/state/brain");
        assert_eq!(
            cache_dir(None, Some(state), report),
            state.join("judge-cache")
        );
        assert_eq!(
            cache_dir(Some(Path::new("/tmp/mine")), Some(state), report),
            Path::new("/tmp/mine")
        );
        assert_eq!(
            cache_dir(None, None, report),
            Path::new("/tmp/run/report.cache")
        );
    }

    #[test]
    fn the_grade_takes_half_of_a_list_and_an_exact_count() {
        let prompt = grade_prompt("Which cities?", "Paris, Rome", "Rome");
        assert!(prompt.contains("at least half"), "{prompt}");
        assert!(prompt.contains("extra items"), "{prompt}");
        assert!(prompt.contains("count must match"), "{prompt}");
    }

    #[test]
    fn a_failing_command_counts_in_no_score() {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("report.json");
        let mut q = question("conv-1", "q", 1);
        q.hits.clear();
        fs::write(
            &report,
            serde_json::json!({"answers": [{"conversation": q.conversation, "question": q.question, "answer": q.answer, "category": 1, "hits": []}]})
                .to_string(),
        )
        .unwrap();
        let verdicts = run(&Args {
            report: &report,
            protocol: Protocol::Brain,
            command: "false",
            judge_command: None,
            out: None,
            cache: None,
            state: None,
            all: true,
            jobs: 1,
            served: false,
            two_step: false,
            search_loop: None,
            part: Part::All,
            base: None,
            debug: None,
        })
        .unwrap();
        assert_eq!(verdicts.questions[0].correct, None);
        assert!(verdicts.questions[0].error.is_some());
        let all = verdicts
            .scores
            .iter()
            .find(|score| score.category == "all")
            .unwrap();
        assert_eq!((all.judged, all.failed), (0, 1));
    }

    #[test]
    fn the_sealed_part_is_fixed_disjoint_and_holds_every_category() {
        let all: Vec<(String, String, u8)> = (0..80_u8)
            .map(|i| ("conv-1".to_string(), format!("question {i}"), 1 + (i % 2)))
            .collect();
        let part = |part: Part, reverse: bool| {
            let mut input = all.clone();
            if reverse {
                input.reverse();
            }
            let mut kept: Vec<(String, String, u8)> = input
                .into_iter()
                .filter(|(conversation, question, _)| part.keeps(conversation, question))
                .collect();
            kept.sort();
            kept
        };
        let open = part(Part::Open, false);
        let sealed = part(Part::Sealed, false);
        assert_eq!(open, part(Part::Open, true));
        assert_eq!(sealed, part(Part::Sealed, true));
        assert!(open.iter().all(|question| !sealed.contains(question)));
        let mut both: Vec<_> = open.iter().chain(&sealed).cloned().collect();
        both.sort();
        assert_eq!(both, part(Part::All, false));
        assert_eq!(both.len(), 80);
        for category in [1, 2] {
            assert!(open.iter().any(|question| question.2 == category));
            assert!(sealed.iter().any(|question| question.2 == category));
        }
        assert!(sealed.len() < open.len());
    }

    #[test]
    fn a_base_run_gives_the_wins_and_losses_per_category() {
        let dir = tempfile::tempdir().unwrap();
        // Grades WRONG for the question named lose and CORRECT for every other
        let script = dir.path().join("agent.sh");
        fs::write(
            &script,
            "#!/bin/sh\ncase \"$1\" in\n  *'Question: lose'*) echo WRONG ;;\n  *'Gold answer'*) echo CORRECT ;;\n  *) echo x ;;\nesac\n",
        )
        .unwrap();
        let case = |question: &str, category: u8| {
            serde_json::json!({
                "conversation": "conv-1",
                "question": question,
                "answer": "x",
                "category": category,
                "hits": [],
            })
        };
        let report = dir.path().join("report.json");
        fs::write(
            &report,
            serde_json::json!({"answers": [
                case("win", 1),
                case("lose", 1),
                case("same", 2),
                case("failed in base", 2),
                case("new", 2),
                case("win two", 2),
            ]})
            .to_string(),
        )
        .unwrap();
        let base_entry = |question: &str, correct: Option<bool>| {
            serde_json::json!({
                "conversation": "conv-1",
                "question": question,
                "category": 1,
                "correct": correct,
            })
        };
        let base = dir.path().join("base.json");
        fs::write(
            &base,
            serde_json::json!({"questions": [
                base_entry("win", Some(false)),
                base_entry("lose", Some(true)),
                base_entry("same", Some(true)),
                base_entry("failed in base", None),
                base_entry("win two", Some(false)),
                base_entry("gone", Some(true)),
            ]})
            .to_string(),
        )
        .unwrap();
        let command = format!("sh {}", script.display());
        let verdicts = run(&Args {
            report: &report,
            protocol: Protocol::Brain,
            command: &command,
            judge_command: None,
            out: None,
            cache: Some(&dir.path().join("cache")),
            state: None,
            all: true,
            jobs: 1,
            served: false,
            two_step: false,
            search_loop: None,
            part: Part::All,
            base: Some(&base),
            debug: None,
        })
        .unwrap();
        let changes = verdicts.changes.as_ref().unwrap();
        let count = |category: &str| {
            let count = &changes.categories[category];
            (count.won, count.lost)
        };
        assert_eq!(count("1"), (1, 1));
        assert_eq!(count("2"), (1, 0));
        assert_eq!(count("all"), (2, 1));
        let printed = table(&verdicts);
        assert!(printed.contains("category  won  lost"), "{printed}");
        assert!(printed.contains("all         2     1"), "{printed}");
    }

    /// An agent that appends each prompt it gets to a log, then replies by the first `cases`
    /// pattern the prompt matches. Returns its command and the log
    fn agent(dir: &Path, name: &str, cases: &str) -> (String, PathBuf) {
        let log = dir.join(format!("{name}.log"));
        let script = dir.join(format!("{name}.sh"));
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n=====\\n' \"$1\" >> {log}\ncase \"$1\" in\n{cases}\nesac\n",
                log = log.display()
            ),
        )
        .unwrap();
        (format!("sh {}", script.display()), log)
    }

    /// The prompts an `agent` got, in the order it got them
    fn prompts(log: &Path) -> Vec<String> {
        fs::read_to_string(log)
            .unwrap_or_default()
            .split("\n=====\n")
            .filter(|prompt| !prompt.is_empty())
            .map(str::to_string)
            .collect()
    }

    fn args<'a>(report: &'a Path, protocol: Protocol, command: &'a str) -> Args<'a> {
        Args {
            report,
            protocol,
            command,
            judge_command: None,
            out: None,
            cache: None,
            state: None,
            all: true,
            jobs: 1,
            served: true,
            two_step: false,
            search_loop: None,
            part: Part::All,
            base: None,
            debug: None,
        }
    }

    fn of<'a>(verdicts: &'a Verdicts, question: &str) -> &'a Judged {
        verdicts
            .questions
            .iter()
            .find(|judged| judged.question.starts_with(question))
            .unwrap()
    }

    fn score_of<'a>(verdicts: &'a Verdicts, category: &str) -> &'a Score {
        verdicts
            .scores
            .iter()
            .find(|score| score.category == category)
            .unwrap()
    }

    #[test]
    fn the_default_protocol_sends_the_prompts_it_always_sent() {
        let dir = tempfile::tempdir().unwrap();
        let (command, log) = agent(
            dir.path(),
            "agent",
            "  *'Gold answer'*) echo CORRECT ;;\n  *) echo '7 May 2023' ;;",
        );
        let report = dir.path().join("report.json");
        fs::write(
            &report,
            serde_json::json!({"dataset": LOCOMO_SHA256, "answers": [{
                "conversation": "conv-26",
                "question": "When did Caroline go to the support group?",
                "answer": "7 May 2023",
                "category": 2,
                "hits": [{"title": "Caroline and Melanie, session 1, 1:56 pm on 8 May, 2023", "text": "Caroline (D1:3): I went yesterday."}],
            }]})
            .to_string(),
        )
        .unwrap();
        let mut args = args(&report, Protocol::Brain, &command);
        args.served = false;
        let verdicts = run(&args).unwrap();
        assert_eq!(
            prompts(&log),
            [
                format!(
                    "{ANSWER_PROMPT}\n\nExcerpts:\n\n### Caroline and Melanie, session 1, 1:56 pm on 8 May, 2023\n\nCaroline (D1:3): I went yesterday.\n\nCase: When did Caroline go to the support group?"
                ),
                format!(
                    "{GRADE_PROMPT}\n\nQuestion: When did Caroline go to the support group?\nGold answer: 7 May 2023\nAnswer: 7 May 2023\n\nReply with one word: CORRECT or WRONG."
                ),
            ]
        );
        assert!(ANSWER_PROMPT.starts_with("You answer a question about a long conversation"));
        assert!(ANSWER_PROMPT.ends_with(
            "Reply \"unknown\" only when nothing in the excerpts bears on the question."
        ));
        assert!(GRADE_PROMPT.starts_with("Grade an answer to a question about a conversation"));
        assert!(GRADE_PROMPT.ends_with("contradicts the gold answer, or says unknown."));
        assert_eq!(verdicts.protocol, "brain");
        let printed = table(&verdicts);
        assert!(
            printed.starts_with(&format!("protocol: brain\nreader and judge: {command}\n")),
            "{printed}"
        );
    }

    #[test]
    fn longmemeval_sends_its_answer_prompt_and_the_grading_prompt_of_each_type() {
        let dir = tempfile::tempdir().unwrap();
        let (command, log) = agent(
            dir.path(),
            "agent",
            "  *'unanswerable question'*) echo yes ;;\n  *'off-by-one'*) echo 'No.' ;;\n  *'Is the model response correct?'*) echo 'Yes' ;;\n  *'Question: How many days'*) echo 'I do not know' ;;\n  *) echo 'The Lisbon marathon' ;;",
        );
        let later = serde_json::json!({"title": "Chat on 2023/05/22 (Mon) 14:05", "snippet": "I ran the Lisbon marathon."}).to_string();
        let earlier = serde_json::json!({"title": "Chat on 2023/05/20 (Sat) 02:21", "snippet": "How do I bake bread?"}).to_string();
        let hits = serde_json::json!([
            {"title": "Chat on 2023/05/22 (Mon) 14:05", "text": "later", "served": later},
            {"title": "Chat on 2023/05/20 (Sat) 02:21", "text": "earlier", "served": earlier},
        ]);
        let case = |id: &str, question: &str, answer: &str, kind: &str, date: Option<&str>| serde_json::json!({"conversation": id, "question": question, "answer": answer, "category": 1, "kind": kind, "question_date": date, "hits": hits});
        let date = Some("2023/05/30 (Tue) 23:40");
        let marathon = "Which marathon did I run?";
        let taper = "How many days before the race did I taper?";
        let report = dir.path().join("report.json");
        fs::write(
            &report,
            serde_json::json!({"dataset": LONGMEMEVAL_SHA256, "abstention": 1, "answers": [
                case("q1", marathon, "The Lisbon marathon", "single-session-user", date),
                case("q2", taper, "18", "temporal-reasoning", date),
                case("q3_abs", "Which triathlon did I run?", "No triathlon is mentioned", "multi-session", date),
            ]})
            .to_string(),
        )
        .unwrap();
        let verdicts = run(&args(&report, Protocol::LongMemEval, &command)).unwrap();
        let sent = prompts(&log);

        let history = format!(
            "\n### Session 1:\nSession Date: 2023/05/20 (Sat) 02:21\nSession Content:\n\n{earlier}\n\n### Session 2:\nSession Date: 2023/05/22 (Mon) 14:05\nSession Content:\n\n{later}\n"
        );
        let filled = |template: &str, slots: [&str; 3]| {
            slots.iter().fold(template.to_string(), |text, slot| {
                text.replacen("{}", slot, 1)
            })
        };
        assert!(
            sent.contains(&filled(
                LONGMEMEVAL_ANSWER,
                [&history, "2023/05/30 (Tue) 23:40", marathon]
            )),
            "{sent:#?}"
        );
        for (template, slots) in [
            (
                LONGMEMEVAL_GRADE,
                [marathon, "The Lisbon marathon", "The Lisbon marathon"],
            ),
            (LONGMEMEVAL_GRADE_TEMPORAL, [taper, "18", "I do not know"]),
            (
                LONGMEMEVAL_GRADE_ABSTENTION,
                [
                    "Which triathlon did I run?",
                    "No triathlon is mentioned",
                    "The Lisbon marathon",
                ],
            ),
        ] {
            assert!(
                sent.contains(&filled(template, slots)),
                "{slots:?}: {sent:#?}"
            );
        }

        assert_eq!(of(&verdicts, marathon).correct, Some(true));
        assert_eq!(
            of(&verdicts, marathon).context_tokens,
            chunk::count_tokens(&history)
        );
        let days = of(&verdicts, "How many days");
        assert_eq!((days.correct, days.refused), (Some(false), true));
        assert_eq!(of(&verdicts, "Which triathlon").correct, Some(true));
        assert!((score_of(&verdicts, "temporal-reasoning").refused - 1.0).abs() < f64::EPSILON);
        assert_eq!(score_of(&verdicts, "single-session-user").judged, 1);
        assert_eq!(score_of(&verdicts, "all").judged, 3);
        let printed = table(&verdicts);
        assert!(printed.starts_with("protocol: longmemeval\n"), "{printed}");
        assert!(
            printed.contains("abstention: 1 questions are not in the report"),
            "{printed}"
        );

        // A report without the question's date names the field and the fix, and calls nothing
        fs::remove_file(&log).unwrap();
        fs::write(
            &report,
            serde_json::json!({"dataset": LONGMEMEVAL_SHA256, "answers": [
                case("q1", marathon, "The Lisbon marathon", "single-session-user", None),
            ]})
            .to_string(),
        )
        .unwrap();
        let err = run(&args(&report, Protocol::LongMemEval, &command)).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("`question_date`"), "{message}");
        assert!(
            message.contains("Rerun brain eval longmemeval"),
            "{message}"
        );
        assert!(prompts(&log).is_empty(), "no call before the check");
    }

    #[test]
    fn a_protocol_of_the_other_dataset_is_an_error_that_names_the_one_that_fits() {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("report.json");
        let write = |dataset: Option<&str>| {
            fs::write(
                &report,
                serde_json::json!({"dataset": dataset, "answers": [{
                    "conversation": "q1",
                    "question": "Which marathon?",
                    "answer": "Lisbon",
                    "category": 1,
                    "hits": [{"title": "Chat on 2023/05/20 (Sat) 02:21", "text": "x", "served": "{}"}],
                }]})
                .to_string(),
            )
            .unwrap();
        };
        write(Some(LOCOMO_SHA256));
        let err = run(&args(&report, Protocol::LongMemEval, "false")).unwrap_err();
        assert!(err.to_string().contains("Use --protocol brain"), "{err:#}");

        // A report that names no dataset is known by what its questions carry
        write(None);
        let err = run(&args(&report, Protocol::LongMemEval, "false")).unwrap_err();
        assert!(err.to_string().contains("`kind`"), "{err:#}");
    }

    #[test]
    fn two_protocols_never_share_a_cached_reply_and_the_default_key_is_unchanged() {
        let key = |protocol| cache_key(protocol, "agent", "prompt");
        assert_eq!(key(Protocol::Brain), hash(&["agent", "prompt"]));
        assert_ne!(key(Protocol::LongMemEval), key(Protocol::Brain));
    }

    #[test]
    fn the_judge_command_grades_and_the_command_only_answers() {
        let dir = tempfile::tempdir().unwrap();
        let (reader, read) = agent(dir.path(), "reader", "  *) echo '7 May 2023' ;;");
        let (judge, graded) = agent(dir.path(), "judge", "  *) echo CORRECT ;;");
        let report = dir.path().join("report.json");
        fs::write(
            &report,
            serde_json::json!({"answers": [{
                "conversation": "conv-1",
                "question": "When?",
                "answer": "7 May 2023",
                "category": 2,
                "hits": [{"title": "s1", "text": "x", "served": "{}"}],
            }]})
            .to_string(),
        )
        .unwrap();
        let mut args = args(&report, Protocol::Brain, &reader);
        args.judge_command = Some(&judge);
        let verdicts = run(&args).unwrap();
        assert_eq!(verdicts.questions[0].correct, Some(true));
        let (read, graded) = (prompts(&read), prompts(&graded));
        assert_eq!((read.len(), graded.len()), (1, 1), "{read:?} {graded:?}");
        assert!(read[0].starts_with(ANSWER_PROMPT), "{read:?}");
        assert!(graded[0].starts_with(GRADE_PROMPT), "{graded:?}");
        assert_eq!(verdicts.command, reader);
        assert_eq!(verdicts.judge_command, judge);
        let printed = table(&verdicts);
        assert!(
            printed.starts_with(&format!(
                "protocol: brain\nreader: {reader}\njudge: {judge}\n"
            )),
            "{printed}"
        );
    }

    #[test]
    fn a_served_answer_reads_the_search_tools_description() {
        let dir = tempfile::tempdir().unwrap();
        let (command, log) = agent(
            dir.path(),
            "agent",
            "  *'Gold answer'*) echo CORRECT ;;\n  *) echo kayak ;;",
        );
        let served = serde_json::json!({"title": "s1", "snippet": "the kayak trip"}).to_string();
        let report = dir.path().join("report.json");
        fs::write(
            &report,
            serde_json::json!({"answers": [{
                "conversation": "conv-1",
                "question": "What boat?",
                "answer": "kayak",
                "category": 4,
                "hits": [{"title": "s1", "text": "a chunk", "served": served}],
            }]})
            .to_string(),
        )
        .unwrap();
        run(&args(&report, Protocol::Brain, &command)).unwrap();
        let sent = prompts(&log);
        assert!(sent[0].contains(SEARCH_DESCRIPTION), "{sent:#?}");
        assert!(!sent[0].contains(GET_DESCRIPTION), "{sent:#?}");

        // The whole chunks are no search output, so their prompt stays as it was
        let mut chunks = args(&report, Protocol::Brain, &command);
        chunks.served = false;
        run(&chunks).unwrap();
        assert!(!prompts(&log)[2].contains(SEARCH_DESCRIPTION));
    }

    #[test]
    fn a_compact_hit_is_its_rank_title_date_and_one_short_line() {
        let served = serde_json::json!({
            "id": "index:48211",
            "title": "Caroline and Melanie, session 4, 10:37 am on 27 June, 2023",
            "snippet": "Caroline (D4:7): I went to the LGBTQ support group again yesterday and it was so powerful, everyone shared their stories and I felt accepted\nMelanie (D4:8): That is great",
            "score": 0.812,
            "date": "2023-06-27",
            "evidence": {"after": {"role": "assistant", "text": "a long turn"}},
        })
        .to_string();
        let shown = compact(3, &served);
        assert_eq!(
            shown,
            "[3] Caroline and Melanie, session 4, 10:37 am on 27 June, 2023, 2023-06-27: Caroline (D4:7): I went to the LGBTQ support group again..."
        );
        assert!(chunk::count_tokens(&shown) <= 50, "{shown}");
        assert_eq!(one_line("short"), "short");
    }

    #[test]
    fn a_pick_names_at_most_two_hits_in_range_once_each() {
        assert_eq!(picked("3, 7", 10), [3, 7]);
        assert_eq!(picked("Open 7 and 7, then 2 and 4", 10), [7, 2]);
        assert_eq!(picked("0, 11, 5", 10), [5]);
        assert_eq!(picked("none of them", 10), Vec::<usize>::new());
    }

    #[test]
    fn two_steps_open_the_named_hit_and_answer_from_what_get_returns() {
        let dir = tempfile::tempdir().unwrap();
        // Opens hit 2, and knows the answer only from the session that opening it returns
        let (command, log) = agent(
            dir.path(),
            "agent",
            "  *'Gold answer'*) echo CORRECT ;;\n  *'Name up to two hits'*) echo 'Open 2' ;;\n  *'paddled a kayak'*) echo kayak ;;\n  *) echo unknown ;;",
        );
        let hit = |n: u8, snippet: &str| {
            serde_json::json!({
                "path": format!("sessions/locomo/2023-05/conv-1-s{n}.md"),
                "title": format!("s{n}"),
                "text": "a chunk",
                "served": serde_json::json!({"id": format!("index:{n}"), "title": format!("s{n}"), "snippet": snippet, "date": "2023-05-08"}).to_string(),
            })
        };
        let note = |n: u8, body: &str| {
            serde_json::json!({"id": format!("index:{n}"), "path": format!("sessions/locomo/2023-05/conv-1-s{n}.md"), "body": body}).to_string()
        };
        let report = |opened: &serde_json::Value| {
            serde_json::json!({
                "dataset": LOCOMO_SHA256,
                "answers": [{
                    "conversation": "conv-1",
                    "question": "What boat?",
                    "answer": "kayak",
                    "category": 4,
                    "evidence": ["D2:3"],
                    "hits": [hit(1, "a walk"), hit(2, "a trip on the lake")],
                }],
                "opened": opened,
            })
            .to_string()
        };
        let path = dir.path().join("report.json");
        fs::write(
            &path,
            report(&serde_json::json!({
                "sessions/locomo/2023-05/conv-1-s1.md": note(1, "we walked"),
                "sessions/locomo/2023-05/conv-1-s2.md": note(2, "Melanie (D2:3): I paddled a kayak"),
            })),
        )
        .unwrap();
        let mut two = args(&path, Protocol::Brain, &command);
        two.served = false;
        two.two_step = true;
        let verdicts = run(&two).unwrap();
        let judged = &verdicts.questions[0];
        assert_eq!(judged.answer.as_deref(), Some("kayak"));
        assert_eq!(judged.correct, Some(true));
        assert_eq!(
            judged.opened.as_deref(),
            Some(&["sessions/locomo/2023-05/conv-1-s2.md".to_string()][..])
        );
        assert_eq!(judged.opened_right, Some(true));
        let (search, open) = (judged.search_tokens.unwrap(), judged.open_tokens.unwrap());
        assert_eq!(
            open,
            chunk::count_tokens(&note(2, "Melanie (D2:3): I paddled a kayak"))
        );
        assert_eq!(judged.context_tokens, search + open);
        let sent = prompts(&log);
        assert_eq!(sent.len(), 3, "a pick, an answer and a grade: {sent:#?}");
        for prompt in &sent[..2] {
            assert!(prompt.contains(SEARCH_DESCRIPTION) && prompt.contains(GET_DESCRIPTION));
            assert!(
                prompt.contains("[2] s2, 2023-05-08: a trip on the lake"),
                "{prompt}"
            );
        }
        assert!(
            !sent[0].contains("index:2"),
            "the rank stands in for the id"
        );
        assert!(!sent[1].contains("we walked"), "only the named hit opens");
        let all = score_of(&verdicts, "all");
        assert_eq!(all.opened_right, Some(1.0));
        assert!(table(&verdicts).contains("opened_right"));

        fs::write(&path, report(&serde_json::json!({}))).unwrap();
        let err = run(&two).unwrap_err();
        assert!(
            err.to_string().contains("rerun brain eval locomo"),
            "{err:#}"
        );
        let mut other = two;
        other.protocol = Protocol::LongMemEval;
        let err = run(&other).unwrap_err();
        assert!(err.to_string().contains("--two-step"), "{err:#}");
    }
}
