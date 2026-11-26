//! `brain eval sessions`: questions written from real sessions, each from one chunk of a session
//! and scored by whether the search finds it. The set is your own, kept in the state folder

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use regex::Regex;
use rusqlite::{Connection, OptionalExtension as _};
use serde::{Deserialize, Serialize};

use crate::clock;
use crate::config::{Config, SESSIONS};
use crate::eval::debug::{Header, Log, QuestionLine};
use crate::eval::history::{self, Entry};
use crate::eval::preflight::Seen;
use crate::eval::{TOP_K, WARM, percentile};
use crate::read::search::search_with;
use crate::store::acl::Access;
use crate::store::db::Writer;
use crate::store::errors::BadQuery;
use crate::store::filters::Filters;
use crate::store::sqlite;

/// Hits counted for the top 3
const TOP_3: usize = 3;
/// The title a collector gives a session it found no title for, which many sessions share
static DEFAULT_TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\w+ session [0-9a-f-]{8,}$").expect("a valid pattern"));

/// One line of the set. Other keys, such as the answer and the chunk, are ignored
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Question {
    pub question: String,
    /// The session the question was written from, as a hit names it
    pub path: String,
    /// That session's title
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Found {
    pub path: String,
    pub title: String,
    /// The path of the session that started this one as a sub-agent
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

/// Where one question's hits put its session
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Marks {
    /// The rank of the source session, its parent or a sub-agent of either, from 1
    pub rank: Option<usize>,
    /// The rank of the first hit that is the source or a session with its exact title, a rerun
    pub task_rank: Option<usize>,
    /// Another session with the source's exact title is among the hits
    pub rerun: bool,
}

#[derive(Debug, Serialize)]
pub struct Case {
    #[serde(flatten)]
    pub question: Question,
    pub hits: Vec<Found>,
    #[serde(flatten)]
    pub marks: Marks,
    pub ms: f64,
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Score {
    pub questions: usize,
    pub strict_10: f64,
    pub strict_3: f64,
    pub task_10: f64,
    pub task_3: f64,
    /// Questions with a same-title rerun of the source among the hits
    pub reruns: usize,
    /// Questions whose session is from before `older_than`, and how many of those were found
    pub older: usize,
    pub older_found: usize,
    pub recent: usize,
    pub recent_found: usize,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub ran_at: String,
    pub set: String,
    pub older_than: String,
    #[serde(flatten)]
    pub score: Score,
    pub p50_ms: f64,
    pub p95_ms: f64,
    /// Searches that ran without a vector list
    pub keyword_only: u64,
    /// Questions the search refused as a bad query, which count as not found
    pub refused: usize,
    pub load: Seen,
    pub cases: Vec<Case>,
}

pub struct Running<'a> {
    pub config: &'a Config,
    pub writer: &'a Writer,
    pub questions: &'a [Question],
    /// The sha256 of the set, for the report and the history
    pub set: &'a str,
    /// Sessions from a month before this one, such as `2026-10`, count as older
    pub older_than: &'a str,
    pub vector_wait: Duration,
    pub load: Seen,
}

/// The set's questions, one JSON object per line, and the sha256 of the file
pub fn read_set(path: &Path) -> Result<(Vec<Question>, String)> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let mut questions = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }

        let question: Question = serde_json::from_str(line)
            .with_context(|| format!("{} line {}", path.display(), n + 1))?;
        questions.push(question);
    }

    if questions.is_empty() {
        bail!("{} has no questions", path.display());
    }

    Ok((questions, history::digest(&bytes)))
}

/**
 * The reference script's rules: strict counts the source alone, by task also a session with its
 * exact title, unless that title is a collector's default. A sub-agent is part of the session that
 * started it, so both count a hit on the source's parent, or on a sub-agent of either. `parent` is
 * the source's parent path
 **/
pub fn marks(question: &Question, parent: Option<&str>, hits: &[Found]) -> Marks {
    let prefix = format!("{SESSIONS}/");
    let session = |hit: &Found| hit.path.starts_with(&prefix);
    let named = !DEFAULT_TITLE.is_match(&question.title);
    let root = parent.unwrap_or(&question.path);
    let source = |hit: &Found| hit.parent.as_deref().unwrap_or(&hit.path) == root;
    let same = |hit: &Found| source(hit) || (session(hit) && named && hit.title == question.title);
    let top = &hits[..hits.len().min(TOP_K)];
    Marks {
        rank: top.iter().position(source).map(|at| at + 1),
        task_rank: top.iter().position(same).map(|at| at + 1),
        rerun: hits
            .iter()
            .any(|hit| session(hit) && !source(hit) && hit.title == question.title),
    }
}

/// The month folder of a session path, `sessions/<agent>/<month>/<file>`
fn month(path: &str) -> &str {
    path.split('/').nth(2).unwrap_or_default()
}

pub fn score(cases: &[(&Question, Marks)], older_than: &str) -> Score {
    let within = |rank: Option<usize>, k: usize| rank.is_some_and(|rank| rank <= k);
    let count = |keep: &dyn Fn(&Marks) -> bool| cases.iter().filter(|(_, m)| keep(m)).count();
    let n = cases.len();
    let mut score = Score {
        questions: n,
        strict_10: share(count(&|m| within(m.rank, TOP_K)), n),
        strict_3: share(count(&|m| within(m.rank, TOP_3)), n),
        task_10: share(count(&|m| within(m.task_rank, TOP_K)), n),
        task_3: share(count(&|m| within(m.task_rank, TOP_3)), n),
        reruns: count(&|m| m.rerun),
        ..Score::default()
    };
    for (question, marks) in cases {
        let found = usize::from(marks.rank.is_some());
        if month(&question.path) < older_than {
            score.older += 1;
            score.older_found += found;
        } else {
            score.recent += 1;
            score.recent_found += found;
        }
    }
    score
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "counts are far below 2^52, so they convert to f64 exactly"
)]
pub(crate) fn share(part: usize, whole: usize) -> f64 {
    if whole == 0 {
        return 0.0;
    }

    part as f64 / whole as f64
}

/// Searches each question as the served search does, with the reranker and every source
pub fn run(args: &Running<'_>, log: &mut Log) -> Result<Report> {
    args.writer.warm_rerank(WARM);
    log.header(&Header::new("sessions", args.config, args.writer), None)?;
    let keyword_only = args.writer.searches().keyword_only;
    let filters = Filters {
        limit: TOP_K,
        vector_wait: args.vector_wait,
        debug: log.ask(),
        ..Filters::default()
    };
    let index = sqlite::reader(&args.config.index_db())?;
    let mut cases = Vec::new();
    let mut refused = 0;
    for question in args.questions {
        let parent = parent_path(&index, &question.path)?;
        let start = Instant::now();
        let (hits, record) = match search_with(
            args.config,
            args.writer,
            &question.question,
            &filters,
            &Access::all(),
        ) {
            Ok(found) => (found.hits, found.trace),
            Err(err) if err.downcast_ref::<BadQuery>().is_some() => {
                refused += 1;
                (Vec::new(), None)
            }
            Err(err) => return Err(err),
        };
        // The trace is built after the search's last stage, so its time is not the search's
        let traced = Duration::from_micros(record.as_ref().map_or(0, |record| record.trace_us));
        let ms = start.elapsed().saturating_sub(traced).as_secs_f64() * 1000.0;
        let hits: Vec<Found> = hits
            .into_iter()
            .map(|hit| Found {
                path: hit.path,
                title: hit.title,
                parent: hit.parent.map(|parent| parent.path),
            })
            .collect();
        let got = marks(question, parent.as_deref(), &hits);
        if let Some(record) = record {
            log.question(QuestionLine::session(question, got.rank, *record))?;
        }
        cases.push(Case {
            question: question.clone(),
            marks: got,
            hits,
            ms,
        });
    }

    let mut times: Vec<f64> = cases.iter().map(|case| case.ms).collect();
    times.sort_by(f64::total_cmp);
    let marked: Vec<(&Question, Marks)> = cases
        .iter()
        .map(|case| (&case.question, case.marks))
        .collect();
    Ok(Report {
        ran_at: clock::now_utc(),
        set: args.set.to_string(),
        older_than: args.older_than.to_string(),
        score: score(&marked, args.older_than),
        p50_ms: percentile(&times, 0.5),
        p95_ms: percentile(&times, 0.95),
        keyword_only: args
            .writer
            .searches()
            .keyword_only
            .saturating_sub(keyword_only),
        refused,
        load: args.load.clone(),
        cases,
    })
}

/// The path of the session that started the session at `path`, if it is a sub-agent
fn parent_path(index: &Connection, path: &str) -> Result<Option<String>> {
    let found = index
        .query_row(
            "SELECT p.path FROM docs d
             JOIN docs p ON p.source = json_extract(d.props, '$.parent') AND p.type = 'session'
             WHERE d.path = ?1 AND d.type = 'session' AND json_type(d.props, '$.parent') = 'text'",
            [path],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found)
}

pub fn table(report: &Report) -> String {
    let score = &report.score;
    let mut out = format!(
        "sessions: {} questions\nstrict top10 {:.3} top3 {:.3} | by task top10 {:.3} top3 {:.3} | questions with a same-title rerun in the hits: {}\n",
        score.questions, score.strict_10, score.strict_3, score.task_10, score.task_3, score.reruns
    );
    let _ = writeln!(
        out,
        "older than {}: {} of {} found, recent: {} of {} found",
        report.older_than, score.older_found, score.older, score.recent_found, score.recent
    );
    let _ = writeln!(
        out,
        "search p50 {:.0} ms, p95 {:.0} ms, keyword only {}, refused {}",
        report.p50_ms, report.p95_ms, report.keyword_only, report.refused
    );
    if report.load.loaded {
        out.push_str("loaded: the machine was busy, these are not numbers to report\n");
    }

    out
}

/// The history line of a run
#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "counts are far below 2^52, so they convert to f64 exactly"
)]
pub fn entry(report: &Report) -> Entry {
    let score = &report.score;
    Entry::new(
        "sessions",
        &report.set,
        Some(&report.load),
        &[
            ("questions", score.questions as f64),
            ("strict@10", score.strict_10),
            ("strict@3", score.strict_3),
            ("task@10", score.task_10),
            ("task@3", score.task_3),
            ("older found", score.older_found as f64),
            ("older", score.older as f64),
            ("p50_ms", report.p50_ms),
            ("p95_ms", report.p95_ms),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(path: &str, title: &str) -> Question {
        Question {
            question: "which port did the invented service move to".to_string(),
            path: path.to_string(),
            title: title.to_string(),
        }
    }

    fn hit(path: &str, title: &str) -> Found {
        Found {
            path: path.to_string(),
            title: title.to_string(),
            parent: None,
        }
    }

    #[test]
    fn by_task_counts_a_rerun_with_the_same_title_and_strict_does_not() {
        let source = question("sessions/claude/2026-09/a.md", "Move the kettle service");
        // The source is at rank 5, a rerun of the same task at rank 2
        let hits = [
            hit("vault/notes/kettle.md", "Kettle notes"),
            hit("sessions/codex/2026-10/b.md", "Move the kettle service"),
            hit("sessions/claude/2026-10/c.md", "Paint the shed"),
            hit("sessions/claude/2026-10/d.md", "Paint the shed"),
            hit("sessions/claude/2026-09/a.md", "Move the kettle service"),
        ];
        let got = marks(&source, None, &hits);
        assert_eq!(
            got,
            Marks {
                rank: Some(5),
                task_rank: Some(2),
                rerun: true
            }
        );

        // A note with the same title is no rerun, only a session is
        let note = [hit("vault/notes/x.md", "Move the kettle service")];
        assert_eq!(marks(&source, None, &note), Marks::default());

        // A collector's default title is shared by unrelated sessions, so it counts for no task
        let untitled = question(
            "sessions/claude/2026-09/e.md",
            "claude session 0a1b2c3d-4e5f",
        );
        let same_default = [hit(
            "sessions/claude/2026-09/f.md",
            "claude session 0a1b2c3d-4e5f",
        )];
        let got = marks(&untitled, None, &same_default);
        assert_eq!(got.task_rank, None);
        // The script counts it as a rerun all the same
        assert!(got.rerun, "{got:?}");

        let cases = [
            (&source, marks(&source, None, &hits)),
            (&untitled, marks(&untitled, None, &same_default)),
        ];
        assert_eq!(
            score(&cases, "2026-10"),
            Score {
                questions: 2,
                strict_10: 0.5,
                strict_3: 0.0,
                task_10: 0.5,
                task_3: 0.5,
                reruns: 2,
                older: 2,
                older_found: 1,
                recent: 0,
                recent_found: 0,
            }
        );
    }

    #[test]
    fn a_hit_on_the_parent_or_a_sub_agent_of_either_finds_the_session() {
        let parent = "sessions/claude/2026-10/p.md";
        let child = |path: &str| Found {
            parent: Some(parent.to_string()),
            ..hit(path, "Read every line")
        };
        let from_parent = question(parent, "Review the parser");
        let from_child = question("sessions/claude/2026-10/agent-a.md", "Read every line");
        let note = hit("vault/notes/parser.md", "Parser");

        // The source's sub-agent at rank 2
        let hits = [note.clone(), child("sessions/claude/2026-10/agent-a.md")];
        assert_eq!(marks(&from_parent, None, &hits).rank, Some(2));
        // The source's parent, and another sub-agent of that parent
        let hits = [note, hit(parent, "Review the parser")];
        assert_eq!(marks(&from_child, Some(parent), &hits).rank, Some(2));
        let hits = [child("sessions/claude/2026-10/agent-b.md")];
        let got = marks(&from_child, Some(parent), &hits);
        assert_eq!((got.rank, got.rerun), (Some(1), false));
        // Without the link the sub-agent is another session
        assert_eq!(marks(&from_child, None, &hits).rank, None);
    }

    #[test]
    fn only_the_top_ten_count_and_the_month_splits_older_from_recent() {
        let source = question("sessions/claude/2026-10/a.md", "Tune the invented oven");
        let mut hits: Vec<Found> = (0..10)
            .map(|n| hit(&format!("vault/notes/{n}.md"), "Filler"))
            .collect();
        hits.push(hit(
            "sessions/claude/2026-10/a.md",
            "Tune the invented oven",
        ));
        let got = marks(&source, None, &hits);
        assert_eq!(got.rank, None);
        let score = score(&[(&source, got)], "2026-10");
        assert_eq!((score.recent, score.recent_found, score.older), (1, 0, 0));
    }

    #[test]
    fn a_set_line_keeps_the_question_path_and_title_and_ignores_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("set.jsonl");
        fs::write(
            &file,
            "{\"doc\":1,\"path\":\"sessions/claude/2026-09/a.md\",\"title\":\"Invented\",\"chunk\":2,\"question\":\"Where is the invented kettle?\",\"answer\":\"Shelf\"}\n\n",
        )
        .unwrap();
        let (questions, hash) = read_set(&file).unwrap();
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].title, "Invented");
        assert_eq!(hash.len(), 12);
        fs::write(&file, "").unwrap();
        assert!(read_set(&file).is_err(), "an empty set is an error");
    }
}
