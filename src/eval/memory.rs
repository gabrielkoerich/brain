//! `brain eval memory`: does brain answer what Claude Code's memory files hold as well as the files
//! do, the bar for turning auto memory off

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::result;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::eval::hash;
use crate::eval::judge::{call, verdict};
use crate::eval::protocol::refuses;
use crate::read::context::context_text;
use crate::read::search::{search_with, served_json};
use crate::store::acl::Access;
use crate::store::db::Writer;
use crate::store::filters::Filters;
use crate::store::sqlite::open_reader;
use crate::text::fsio::atomic_write;
use crate::vault::repo::repo_of_project;
use crate::{clock, parse, text::chunk};

/// The index Claude Code loads at the start of every session
const MEMORY_INDEX: &str = "MEMORY.md";
/// Claude Code loads this many lines of `MEMORY.md`
const INDEX_LINES: usize = 200;
const QUESTIONS_PER_FILE: usize = 2;

const WRITE_PROMPT: &str = "Below is a memory file that an AI coding agent keeps about a project \
and its owner. Write two questions that an agent working in this project would need answered, each \
answered by this file alone. Each question must make sense without the file, so name the thing it \
asks about. Keep each answer short. Reply with the two pairs and nothing else, each as two lines:\n\
Q: <question>\nA: <answer>";

const ANSWER_PROMPT: &str = "You are a coding agent at the start of a session. Below is what you \
were given about the project and its owner. Answer the question using only it. Reply with the answer \
only, in one sentence or less. Reply \"unknown\" only when nothing below bears on the question.";

const GRADE_PROMPT: &str = "Grade an answer to a question about what a coding agent remembers of a \
project and its owner, against the gold answer. It is CORRECT when it states the same fact as the \
gold answer, even in other words or with more detail. It is WRONG when it misses the point, \
contradicts the gold answer, or says unknown.";

/// The questions and the files they were written from
#[derive(Debug, Serialize, Deserialize)]
pub struct Set {
    /// The Claude projects folder the files were read from
    pub memory: PathBuf,
    pub written_at: String,
    /// The command that wrote the questions. None when each question is a file's description
    pub written_by: Option<String>,
    /// Each memory file and each `MEMORY.md` as it was read, by its path under `memory`, so a run
    /// on another machine needs no copy of the folder
    pub files: BTreeMap<String, String>,
    pub questions: Vec<Question>,
    /// Files with no question, and why
    pub skipped: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Question {
    pub project: String,
    /// The memory file, as `<encoded project dir>/memory/<name>`
    pub file: String,
    /// The `source` that `brain import claude-memory` gives the note of this file
    pub source: String,
    pub question: String,
    /// None when the question is the file's description, which only `run` can score
    pub answer: Option<String>,
}

pub struct Writing<'a> {
    pub memory: &'a Path,
    pub home: &'a Path,
    /// Writes the questions. None takes each file's description as its one question
    pub command: Option<&'a str>,
    pub cache: &'a Path,
    pub jobs: usize,
}

/// What `run` writes: both arms' context for each question
#[derive(Debug, Serialize, Deserialize)]
pub struct Report {
    pub ran_at: String,
    /// The machine was busy, so these are not numbers to report
    pub loaded: bool,
    pub files: Recall,
    pub brain: Recall,
    pub cases: Vec<Case>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Recall {
    pub questions: usize,
    /// Share of the questions whose memory is in the arm's context
    pub found: f64,
    pub context_tokens: f64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Case {
    #[serde(flatten)]
    pub question: Question,
    pub files: Reading,
    pub brain: Reading,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Reading {
    /// The memory the question came from is in `text`
    pub found: bool,
    /// cl100k tokens of `text`
    pub context_tokens: usize,
    pub text: String,
}

pub struct Running<'a> {
    pub config: &'a Config,
    pub writer: &'a Writer,
    pub set: &'a Set,
    pub vector_wait: Duration,
    pub loaded: bool,
}

pub struct Judging<'a> {
    pub report: &'a Report,
    pub command: &'a str,
    pub judge_command: Option<&'a str>,
    pub cache: &'a Path,
    pub jobs: usize,
}

#[derive(Debug, Serialize)]
pub struct Verdicts {
    pub command: String,
    pub judge_command: String,
    pub loaded: bool,
    pub files: Score,
    pub brain: Score,
    /// brain is at or above the files' accuracy at no more tokens, the bar for turning auto memory off
    pub bar_met: bool,
    pub questions: Vec<Judged>,
}

#[derive(Debug, Serialize)]
pub struct Score {
    pub judged: usize,
    pub failed: usize,
    pub accuracy: f64,
    pub refused: f64,
    pub context_tokens: f64,
}

#[derive(Debug, Serialize)]
pub struct Judged {
    pub project: String,
    pub file: String,
    pub question: String,
    pub gold: String,
    pub files: Answer,
    pub brain: Answer,
}

#[derive(Debug, Default, Serialize)]
pub struct Answer {
    pub answer: Option<String>,
    pub refused: bool,
    /// None when a call failed, so the question counts in no score
    pub correct: Option<bool>,
    pub context_tokens: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

struct MemoryFile {
    project: String,
    /// The path under the memory folder, which keys `Set::files`
    key: String,
    source: String,
    text: String,
}

/// What `memory_files` read: the memory files, each `MEMORY.md` by its key, and what was skipped
struct Scan {
    found: Vec<MemoryFile>,
    indexes: BTreeMap<String, String>,
    skipped: Vec<String>,
}

/// `<state>/eval/memory/<name>`, where the private set and its reports live
pub fn state_path(state: Option<&Path>, name: &str) -> Result<PathBuf> {
    let state = state.context("brain has no state folder, set BRAIN_STATE_DIR or HOME")?;
    Ok(state.join("eval").join("memory").join(name))
}

/// `cache`, else `judge-cache` in the state folder, which `brain eval judge` keeps its replies in too
pub fn cache_path(cache: Option<&Path>, state: Option<&Path>) -> Result<PathBuf> {
    match cache {
        Some(cache) => Ok(cache.to_path_buf()),
        None => Ok(state
            .context("brain has no state folder, set BRAIN_STATE_DIR or HOME, or pass --cache")?
            .join("judge-cache")),
    }
}

pub fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    atomic_write(path, &serde_json::to_vec_pretty(value)?)
}

pub fn questions(args: &Writing<'_>) -> Result<Set> {
    let Scan {
        found,
        indexes,
        mut skipped,
    } = memory_files(args.memory, args.home)?;
    if found.is_empty() {
        bail!(
            "no memory files of a known repo under {}",
            args.memory.display()
        );
    }

    let written = each(&found, args.jobs, |file| match args.command {
        None => described(file),
        Some(command) => {
            let prompt = format!("{WRITE_PROMPT}\n\nMemory file:\n\n{}", file.text);
            let reply = ask(args.cache, command, &prompt)?;
            let pairs = pairs(&reply);
            if pairs.is_empty() {
                bail!("the reply holds no Q: and A: lines: {reply}");
            }
            Ok(pairs
                .into_iter()
                .take(QUESTIONS_PER_FILE)
                .map(|(question, answer)| question_of(file, question, Some(answer)))
                .collect())
        }
    });
    let mut questions = Vec::new();
    for (file, written) in found.iter().zip(written) {
        match written {
            Ok(written) => questions.extend(written),
            Err(err) => skipped.push(format!("{}: {err:#}", file.key)),
        }
    }

    let mut files = indexes;
    files.extend(found.into_iter().map(|file| (file.key, file.text)));
    Ok(Set {
        memory: args.memory.to_path_buf(),
        written_at: clock::now_utc(),
        written_by: args.command.map(str::to_string),
        files,
        questions,
        skipped,
    })
}

/// The one question of a file with no model: its description, which `run` scores by recall alone
fn described(file: &MemoryFile) -> Result<Vec<Question>> {
    let description = parse(&file.key, &file.text)
        .description
        .filter(|description| !description.trim().is_empty())
        .context("no description")?;
    Ok(vec![question_of(file, description, None)])
}

fn question_of(file: &MemoryFile, question: String, answer: Option<String>) -> Question {
    Question {
        project: file.project.clone(),
        file: file.key.clone(),
        source: file.source.clone(),
        question,
        answer,
    }
}

/// The memory files of every project dir that maps to a repo, as `brain import claude-memory` maps it
fn memory_files(memory: &Path, home: &Path) -> Result<Scan> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(memory)
        .with_context(|| format!("read {}", memory.display()))?
        .filter_map(result::Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect();
    dirs.sort();

    let mut read = Scan {
        found: Vec::new(),
        indexes: BTreeMap::new(),
        skipped: Vec::new(),
    };
    for dir in dirs {
        let Some(encoded) = dir.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Ok(entries) = fs::read_dir(dir.join("memory")) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .filter_map(result::Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| {
                Path::new(name).extension().and_then(|ext| ext.to_str()) == Some("md")
                    && !name.starts_with('.')
            })
            .collect();
        names.sort();
        let project = repo_of_project(&dir, home);
        for name in names {
            let key = format!("{encoded}/memory/{name}");
            let Some(project) = &project else {
                read.skipped.push(format!("{key}: no repo"));
                continue;
            };
            let Ok(text) = fs::read_to_string(dir.join("memory").join(&name)) else {
                read.skipped.push(format!("{key}: not utf-8"));
                continue;
            };
            if name == MEMORY_INDEX {
                read.indexes.insert(key, text);
                continue;
            }

            read.found.push(MemoryFile {
                project: project.clone(),
                source: format!("claude:memory/{encoded}/{name}"),
                key,
                text,
            });
        }
    }
    Ok(read)
}

/// The question and answer pairs of a reply, from its `Q:` and `A:` lines
fn pairs(reply: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut asked: Option<String> = None;
    for line in reply.lines() {
        let line = line.replace("**", "");
        let line = line.trim().trim_start_matches(|c: char| {
            c == '-' || c == '.' || c == ')' || c.is_ascii_digit() || c.is_whitespace()
        });
        if let Some(question) = line.strip_prefix("Q:") {
            asked = Some(question.trim().to_string());
        } else if let Some(answer) = line.strip_prefix("A:")
            && let Some(question) = asked.take()
            && !question.is_empty()
        {
            pairs.push((question, answer.trim().to_string()));
        }
    }
    pairs
}

/// Reads both arms for each question with no model: the files as Claude Code loads them, and what
/// `brain context` injects plus one `search` for the question
pub fn run(args: &Running<'_>) -> Result<Report> {
    if args.set.questions.is_empty() {
        bail!("the set has no questions");
    }

    let mut contexts: HashMap<&str, String> = HashMap::new();
    for question in &args.set.questions {
        if !contexts.contains_key(question.project.as_str()) {
            let text = context_text(
                args.config,
                Some(&question.project),
                None,
                None,
                &Access::all(),
            )?;
            contexts.insert(&question.project, text);
        }
    }

    let mut cases = Vec::new();
    for question in &args.set.questions {
        let files = files_reading(args.set, question)?;
        let context = contexts
            .get(question.project.as_str())
            .map_or("", String::as_str);
        let brain = brain_reading(args, question, context)?;
        cases.push(Case {
            question: question.clone(),
            files,
            brain,
        });
    }

    Ok(Report {
        ran_at: clock::now_utc(),
        loaded: args.loaded,
        files: recall(cases.iter().map(|case| &case.files)),
        brain: recall(cases.iter().map(|case| &case.brain)),
        cases,
    })
}

/// `MEMORY.md` as Claude Code loads it, then the file the question came from. This is the best
/// case for the files: the agent always opens the right file from the index
fn files_reading(set: &Set, question: &Question) -> Result<Reading> {
    let file = set
        .files
        .get(&question.file)
        .with_context(|| format!("the set does not hold {}", question.file))?;
    let (dir, name) = question
        .file
        .rsplit_once('/')
        .unwrap_or(("", question.file.as_str()));
    let mut text = String::new();
    if let Some(index) = set.files.get(&format!("{dir}/{MEMORY_INDEX}")) {
        let head: Vec<&str> = index.lines().take(INDEX_LINES).collect();
        let _ = write!(text, "# {MEMORY_INDEX}\n\n{}\n\n", head.join("\n"));
    }
    let _ = write!(text, "# {name}\n\n{}", file.trim());
    Ok(Reading {
        found: true,
        context_tokens: chunk::count_tokens(&text),
        text,
    })
}

fn brain_reading(args: &Running<'_>, question: &Question, context: &str) -> Result<Reading> {
    let filters = Filters {
        boost_project: Some(question.project.clone()),
        vector_wait: args.vector_wait,
        ..Filters::default()
    };
    let found = search_with(
        args.config,
        args.writer,
        &question.question,
        &filters,
        &Access::all(),
    )?;
    let notes = notes_of(args.config, &question.source)?;
    let mut hit_note = false;
    let mut served = Vec::new();
    for hit in found.hits {
        hit_note |= notes.iter().any(|(path, _)| *path == hit.path);
        served.push(served_json(hit)?);
    }
    // A note's whole body is in the context under its title, a title alone in a list is not
    let in_context = notes.iter().any(|(_, title)| {
        context
            .lines()
            .any(|line| line.strip_prefix("## ") == Some(title.as_str()))
    });
    let text = format!("{context}\n\n# search\n\n[{}]", served.join(","));
    Ok(Reading {
        found: hit_note || in_context,
        context_tokens: chunk::count_tokens(&text),
        text,
    })
}

/// The path and title of each note in brain that holds the memory file with this `source`
fn notes_of(config: &Config, source: &str) -> Result<Vec<(String, String)>> {
    let mut notes = Vec::new();
    for db in [config.index_db(), config.personal_db()] {
        if !db.exists() {
            continue;
        }

        let conn = open_reader(&db)?;
        let mut stmt = conn.prepare("SELECT path, title FROM docs WHERE source = ?1")?;
        let rows = stmt.query_map(params![source], |row| Ok((row.get(0)?, row.get(1)?)))?;
        for row in rows {
            notes.push(row?);
        }
    }
    Ok(notes)
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "counts of questions and tokens are far below 2^52, so they convert to f64 exactly"
)]
fn recall<'a>(readings: impl Iterator<Item = &'a Reading>) -> Recall {
    let (mut questions, mut found, mut tokens) = (0_usize, 0_usize, 0_usize);
    for reading in readings {
        questions += 1;
        found += usize::from(reading.found);
        tokens += reading.context_tokens;
    }
    let n = questions.max(1) as f64;
    Recall {
        questions,
        found: found as f64 / n,
        context_tokens: tokens as f64 / n,
    }
}

/// Answers each question from each arm's context with `command`, and grades the answers
pub fn judge(args: &Judging<'_>) -> Result<Verdicts> {
    if let Some(case) = args
        .report
        .cases
        .iter()
        .find(|case| case.question.answer.is_none())
    {
        bail!(
            "{} has no answer, so it cannot be graded. Write the set with --command",
            case.question.file
        );
    }

    let judge_command = args.judge_command.unwrap_or(args.command);
    let questions = each(&args.report.cases, args.jobs, |case| {
        let gold = case.question.answer.clone().unwrap_or_default();
        let [files, brain] = [&case.files, &case.brain].map(|reading| {
            answer(
                args.cache,
                args.command,
                judge_command,
                case,
                &gold,
                reading,
            )
        });
        Judged {
            project: case.question.project.clone(),
            file: case.question.file.clone(),
            question: case.question.question.clone(),
            gold,
            files,
            brain,
        }
    });
    let files = score(questions.iter().map(|judged| &judged.files));
    let brain = score(questions.iter().map(|judged| &judged.brain));
    let bar_met = brain.failed == 0
        && files.failed == 0
        && brain.accuracy >= files.accuracy
        && brain.context_tokens <= files.context_tokens;
    Ok(Verdicts {
        command: args.command.to_string(),
        judge_command: judge_command.to_string(),
        loaded: args.report.loaded,
        files,
        brain,
        bar_met,
        questions,
    })
}

fn answer(
    cache: &Path,
    command: &str,
    judge_command: &str,
    case: &Case,
    gold: &str,
    reading: &Reading,
) -> Answer {
    let mut out = Answer {
        context_tokens: reading.context_tokens,
        ..Answer::default()
    };
    let prompt = format!(
        "{ANSWER_PROMPT}\n\nProject: {}\n\nContext:\n\n{}\n\nQuestion: {}",
        case.question.project, reading.text, case.question.question
    );
    let reply = match ask(cache, command, &prompt) {
        Ok(reply) => reply,
        Err(err) => {
            out.error = Some(format!("answer: {err:#}"));
            return out;
        }
    };
    out.refused = refuses(&reply);
    let grade = format!(
        "{GRADE_PROMPT}\n\nQuestion: {}\nGold answer: {gold}\nAnswer: {reply}\n\nReply with one word: CORRECT or WRONG.",
        case.question.question
    );
    out.answer = Some(reply);
    match ask(cache, judge_command, &grade) {
        Ok(reply) => match verdict(&reply) {
            Some(correct) => out.correct = Some(correct),
            None => out.error = Some(format!("grade without a verdict: {reply}")),
        },
        Err(err) => out.error = Some(format!("grade: {err:#}")),
    }
    out
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "counts of questions and tokens are far below 2^52, so they convert to f64 exactly"
)]
fn score<'a>(answers: impl Iterator<Item = &'a Answer>) -> Score {
    let (mut n, mut judged, mut right, mut answered, mut refused, mut tokens) =
        (0_usize, 0_usize, 0_usize, 0_usize, 0_usize, 0_usize);
    for answer in answers {
        n += 1;
        tokens += answer.context_tokens;
        answered += usize::from(answer.answer.is_some());
        refused += usize::from(answer.refused);
        if let Some(correct) = answer.correct {
            judged += 1;
            right += usize::from(correct);
        }
    }
    Score {
        judged,
        failed: n - judged,
        accuracy: right as f64 / judged.max(1) as f64,
        refused: refused as f64 / answered.max(1) as f64,
        context_tokens: tokens as f64 / n.max(1) as f64,
    }
}

/// `command`'s reply to `prompt`, from the cache when it answered the prompt before
pub(super) fn ask(cache: &Path, command: &str, prompt: &str) -> Result<String> {
    let path = cache.join(hash(&[command, prompt]));
    if let Ok(reply) = fs::read_to_string(&path) {
        return Ok(reply);
    }

    call(command, prompt, &path)
}

/// `work` on each item with `jobs` threads, the results in the order of the items
pub(super) fn each<T: Sync, R: Send>(
    items: &[T],
    jobs: usize,
    work: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let done = Mutex::new(Vec::with_capacity(items.len()));
    thread::scope(|scope| {
        for _ in 0..jobs.max(1) {
            scope.spawn(|| {
                loop {
                    let at = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(at) else {
                        break;
                    };
                    let out = work(item);
                    if let Ok(mut done) = done.lock() {
                        done.push((at, out));
                    }
                }
            });
        }
    });
    let mut done = done.into_inner().unwrap_or_default();
    done.sort_by_key(|(at, _)| *at);
    done.into_iter().map(|(_, out)| out).collect()
}

pub fn set_summary(set: &Set) -> String {
    let files = set
        .files
        .keys()
        .filter(|key| !key.ends_with(MEMORY_INDEX))
        .count();
    format!(
        "memory set: {} questions from {files} files, {} skipped",
        set.questions.len(),
        set.skipped.len()
    )
}

pub fn recall_table(report: &Report) -> String {
    let mut out = String::from("arm    questions  found  context_tokens\n");
    for (name, recall) in [("files", &report.files), ("brain", &report.brain)] {
        let _ = writeln!(
            out,
            "{name:<5}  {:>9}  {:>5.3}  {:>14.0}",
            recall.questions, recall.found, recall.context_tokens
        );
    }
    if report.loaded {
        out.push_str("loaded: the machine was busy, these are not numbers to report\n");
    }
    out
}

pub fn verdict_table(verdicts: &Verdicts) -> String {
    let mut out = if verdicts.command == verdicts.judge_command {
        format!("reader and judge: {}\n", verdicts.command)
    } else {
        format!(
            "reader: {}\njudge: {}\n",
            verdicts.command, verdicts.judge_command
        )
    };
    out.push_str("arm    judged  failed  accuracy  refused  context_tokens\n");
    for (name, score) in [("files", &verdicts.files), ("brain", &verdicts.brain)] {
        let _ = writeln!(
            out,
            "{name:<5}  {:>6}  {:>6}  {:>8.3}  {:>7.3}  {:>14.0}",
            score.judged, score.failed, score.accuracy, score.refused, score.context_tokens
        );
    }
    let _ = writeln!(
        out,
        "bar (brain at or above the files' accuracy at no more tokens): {}",
        if verdicts.bar_met { "met" } else { "not met" }
    );
    if verdicts.loaded {
        out.push_str("loaded: the run was on a busy machine, these are not numbers to report\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::import::import_claude_memory;
    use crate::{config, upkeep::ingest};

    const BREW: &str = "---\nname: coffee-brew\ndescription: How Alice brews the team coffee\nmetadata:\n  type: feedback\n---\n\nAlice brews the team coffee with a moka pot, never a French press.\n";
    const PORT: &str = "---\nname: service-port\ndescription: The port the billing service listens on\nmetadata:\n  type: project\n---\n\nThe billing service listens on port 7733 since the move off 7411.\n";

    struct Tree {
        dir: tempfile::TempDir,
        config: Config,
        home: PathBuf,
        memory: PathBuf,
        cache: PathBuf,
    }

    impl Tree {
        /// Two memory files of the repo `billing`, of which only the first reaches brain
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            let memory = dir.path().join("claude/projects");
            let vault = dir.path().join("vault");
            let data = dir.path().join("data");
            for path in [&home.join("Projects/billing"), &vault, &data] {
                fs::create_dir_all(path).unwrap();
            }
            let config = config::parse(&format!(
                r#"
vault = "{vault}"
data_dir = "{data}"
[[sources]]
name = "vault"
path = "{vault}"
glob = "**/*.md"
scope = "global"
read_only = false
"#,
                vault = vault.display(),
                data = data.display()
            ))
            .unwrap();
            let project = memory.join("-home-alice-Projects-billing");
            let files = project.join("memory");
            fs::create_dir_all(&files).unwrap();
            // The folder's transcript records where Claude ran, under the test home
            fs::write(
                project.join("t.jsonl"),
                format!(
                    "{{\"cwd\":\"{}\"}}\n",
                    home.join("Projects/billing").display()
                ),
            )
            .unwrap();
            fs::write(files.join("coffee-brew.md"), BREW).unwrap();
            fs::write(
                files.join(MEMORY_INDEX),
                "- [coffee brew](coffee-brew.md), moka pot\n",
            )
            .unwrap();
            let writer = Writer::open(&config).unwrap();
            import_claude_memory(&config, &memory, &home, &writer).unwrap();
            ingest::ingest(&config, &writer).unwrap();
            drop(writer);
            // Written after the import, so brain never holds it
            fs::write(files.join("service-port.md"), PORT).unwrap();
            let cache = dir.path().join("cache");
            Self {
                dir,
                config,
                home,
                memory,
                cache,
            }
        }

        fn questions(&self, command: Option<&str>) -> Set {
            questions(&Writing {
                memory: &self.memory,
                home: &self.home,
                command,
                cache: &self.cache,
                jobs: 2,
            })
            .unwrap()
        }

        fn run(&self, set: &Set) -> Report {
            let writer = Writer::open(&self.config).unwrap();
            run(&Running {
                config: &self.config,
                writer: &writer,
                set,
                vector_wait: Duration::ZERO,
                loaded: false,
            })
            .unwrap()
        }

        fn judge(&self, report: &Report, command: &str) -> Result<Verdicts> {
            judge(&Judging {
                report,
                command,
                judge_command: None,
                cache: &self.cache,
                jobs: 2,
            })
        }
    }

    /// A model that writes one pair per file, answers from the context it is given and grades by
    /// the gold answer
    fn agent(dir: &Path) -> String {
        let script = dir.join("agent.sh");
        fs::write(
            &script,
            r#"#!/bin/sh
case "$1" in
  *"Write two questions"*"moka pot"*) printf 'Q: **How does Alice brew the team coffee?**\nA: With a moka pot\n' ;;
  *"Write two questions"*"port 7733"*) printf '1. Q: Which port does the billing service listen on?\nA: 7733\n' ;;
  *"Grade an answer"*"Gold answer: With a moka pot"*"Answer: moka pot"*) echo CORRECT ;;
  *"Grade an answer"*"Gold answer: 7733"*"Answer: 7733"*) echo CORRECT ;;
  *"Grade an answer"*) echo WRONG ;;
  *"never a French press"*"Question: How does Alice"*) echo "moka pot" ;;
  *"port 7733"*"Question: Which port"*) echo 7733 ;;
  *) echo unknown ;;
esac
"#,
        )
        .unwrap();
        format!("sh {}", script.display())
    }

    #[test]
    fn with_no_model_each_description_is_a_question_and_brain_finds_only_what_it_imported() {
        let tree = Tree::new();
        let set = tree.questions(None);
        assert_eq!(set.written_by, None);
        let asked: Vec<&str> = set.questions.iter().map(|q| q.question.as_str()).collect();
        assert_eq!(
            asked,
            [
                "How Alice brews the team coffee",
                "The port the billing service listens on"
            ]
        );
        assert!(
            set.questions
                .iter()
                .all(|q| q.project == "billing" && q.answer.is_none()),
            "{set:?}"
        );
        assert_eq!(set.files.len(), 3, "both files and the index");

        let report = tree.run(&set);
        assert!(
            report.cases.iter().all(|case| case.files.found),
            "{report:?}"
        );
        assert!(
            report.cases[0].files.text.starts_with("# MEMORY.md"),
            "{}",
            report.cases[0].files.text
        );
        assert!(
            report.cases[0].brain.found,
            "{}",
            report.cases[0].brain.text
        );
        assert!(
            !report.cases[1].brain.found,
            "{}",
            report.cases[1].brain.text
        );
        assert_eq!(report.files.found, 1.0);
        assert_eq!(report.brain.found, 0.5);
        assert!(report.brain.context_tokens > 0.0, "{report:?}");
        assert!(report.files.context_tokens > 0.0, "{report:?}");
        let table = recall_table(&report);
        assert!(table.contains("brain          2  0.500"), "{table}");
    }

    #[test]
    fn a_model_writes_the_questions_and_the_judge_grades_both_arms() {
        let tree = Tree::new();
        let command = agent(tree.dir.path());
        let set = tree.questions(Some(&command));
        assert!(set.skipped.is_empty(), "{:?}", set.skipped);
        assert_eq!(set.questions.len(), 2);
        assert_eq!(
            set.questions[0].question,
            "How does Alice brew the team coffee?"
        );
        assert_eq!(set.questions[0].answer.as_deref(), Some("With a moka pot"));

        let report = tree.run(&set);
        let verdicts = tree.judge(&report, &command).unwrap();
        assert_eq!(verdicts.files.accuracy, 1.0, "{verdicts:?}");
        // brain never imported the port file, so it cannot answer it
        assert_eq!(verdicts.brain.accuracy, 0.5, "{verdicts:?}");
        assert_eq!(verdicts.brain.refused, 0.5, "{verdicts:?}");
        assert!(!verdicts.bar_met, "{verdicts:?}");
        let table = verdict_table(&verdicts);
        assert!(table.contains("not met"), "{table}");

        // The replies are cached, so a second run with no agent at all grades the same
        fs::write(tree.dir.path().join("agent.sh"), "#!/bin/sh\nexit 1\n").unwrap();
        let again = tree.judge(&report, &command).unwrap();
        assert_eq!(again.brain.accuracy, verdicts.brain.accuracy);
        assert_eq!(again.brain.failed, 0, "{again:?}");
    }

    #[test]
    fn a_set_of_descriptions_cannot_be_judged() {
        let tree = Tree::new();
        let report = tree.run(&tree.questions(None));
        let err = tree.judge(&report, "false").unwrap_err();
        assert!(format!("{err:#}").contains("--command"), "{err:#}");
    }

    #[test]
    fn pairs_read_numbered_and_bold_lines_and_drop_an_answer_with_no_question() {
        let reply =
            "A: stray\n1. **Q:** Where is it?\n**A:** Here\n- Q: When?\n- A: Now\nQ:\nA: none\n";
        assert_eq!(
            pairs(reply),
            [
                ("Where is it?".to_string(), "Here".to_string()),
                ("When?".to_string(), "Now".to_string())
            ]
        );
    }
}
