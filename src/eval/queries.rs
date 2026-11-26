//! `brain eval queries`: a list of note queries, scored by recall@10 and MRR against one pool of
//! every system's top 10 that a model marked. The set is your own, kept in the state folder

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::clock;
use crate::config::Config;
use crate::eval::history::{self, Entry};
use crate::eval::memory::{ask, each};
use crate::eval::preflight::Seen;
use crate::eval::sessions::share;
use crate::eval::{TOP_K, WARM, percentile};
use crate::read::search::search_with;
use crate::store::acl::Access;
use crate::store::db::Writer;
use crate::store::errors::BadQuery;
use crate::store::filters::Filters;
use crate::text::fsio::atomic_write;

/// The characters of each pooled note the judge reads, as the reference script does
const NOTE_CHARS: usize = 500;
const BRAIN: &str = "brain";

/// One system's top 10 for each query, as paths inside the source
#[derive(Debug, Clone)]
pub struct System {
    pub name: String,
    pub lists: Vec<Vec<String>>,
}

/// One query of the judgement: the pool of every system's top 10 and the notes marked relevant.
/// The reference script writes the same shape, so its files score here with no model
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Judged {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub pool: usize,
    #[serde(default)]
    pub relevant: usize,
    #[serde(default)]
    pub pool_paths: Vec<String>,
    #[serde(default)]
    pub rel_paths: Vec<String>,
    /// Each system's score when it was judged, for a reader of the file. Scoring ignores it
    #[serde(flatten)]
    pub scores: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SystemScore {
    pub name: String,
    pub recall: f64,
    pub mrr: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CaseScore {
    pub name: String,
    pub recall: f64,
    pub rr: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Case {
    pub query: String,
    /// The notes marked relevant, absent when the query was not judged or the judge failed
    pub relevant: Option<usize>,
    pub systems: Vec<CaseScore>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Scores {
    pub systems: Vec<SystemScore>,
    /// Queries with at least one relevant note, the ones the means are over
    pub counted: usize,
    /// Queries the judgement does not hold
    pub unjudged: usize,
    /// Queries whose judge call failed
    pub errors: usize,
    /// Queries with no relevant note in the pool
    pub no_relevant: usize,
    /// brain hits outside the pool, which count as not relevant until the pool is judged again
    pub unpooled: usize,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub ran_at: String,
    pub set: String,
    /// The sha256 of the judgement file, since the numbers compare only within one pool
    pub pool: String,
    pub source: String,
    #[serde(flatten)]
    pub scores: Scores,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub keyword_only: u64,
    pub refused: usize,
    pub load: Seen,
    pub hits: Vec<Vec<String>>,
    pub cases: Vec<Case>,
}

pub struct Running<'a> {
    pub config: &'a Config,
    pub writer: &'a Writer,
    pub queries: &'a [String],
    /// The source the queries search, such as `notes`
    pub source: &'a str,
    pub vector_wait: Duration,
}

/// What brain's searches found, with their times
pub struct Searched {
    pub system: System,
    pub times: Vec<f64>,
    pub keyword_only: u64,
    pub refused: usize,
}

pub struct Judging<'a> {
    pub command: &'a str,
    pub cache: &'a Path,
    pub jobs: usize,
    /// The source's folder, which the judge reads each pooled note from
    pub root: &'a Path,
    pub today: &'a str,
}

/// The queries, one per line, and the sha256 of the file. A blank line is an error, since the
/// answer files of other systems match the queries by line
pub fn read_queries(path: &Path) -> Result<(Vec<String>, String)> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let mut queries = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            bail!("{} line {} is empty", path.display(), n + 1);
        }

        queries.push(line.to_string());
    }

    if queries.is_empty() {
        bail!("{} has no queries", path.display());
    }

    Ok((queries, history::digest(&bytes)))
}

/// Another system's answers, one JSON line per query: an array of hits with a `path` or `file`,
/// or a brain `/api/search` response. An empty line is a query with no hits
pub fn read_other(name: &str, path: &Path, source: &str, queries: usize) -> Result<System> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut lists = Vec::new();
    for (n, line) in text.lines().enumerate() {
        lists.push(
            other_paths(line, source)
                .with_context(|| format!("{} line {}", path.display(), n + 1))?,
        );
    }

    if lists.len() < queries {
        bail!(
            "{} has {} lines for {queries} queries",
            path.display(),
            lists.len()
        );
    }

    lists.truncate(queries);
    Ok(System {
        name: name.to_string(),
        lists,
    })
}

fn other_paths(line: &str, source: &str) -> Result<Vec<String>> {
    if line.trim().is_empty() {
        return Ok(Vec::new());
    }

    let value: Value = serde_json::from_str(line)?;
    let prefix = format!("{source}/");
    let file = |hit: &Value| {
        let file = hit
            .get("path")
            .or_else(|| hit.get("file"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        file.strip_prefix(&prefix).unwrap_or(file).to_string()
    };
    let paths: Vec<String> = match &value {
        Value::Array(hits) => hits.iter().map(file).collect(),
        Value::Object(map) => match (map.get("hits"), map.get("results")) {
            (Some(Value::Array(hits)), _) => in_source(
                hits.iter()
                    .filter_map(|hit| hit.get("path").and_then(Value::as_str)),
                source,
            ),
            (_, Some(Value::Array(hits))) => hits.iter().map(file).collect(),
            _ => Vec::new(),
        },
        _ => bail!("not a list of hits"),
    };
    Ok(paths.into_iter().take(TOP_K).collect())
}

/// The hits of one source as paths inside it, the first 10
fn in_source<'a>(paths: impl Iterator<Item = &'a str>, source: &str) -> Vec<String> {
    let prefix = format!("{source}/");
    paths
        .filter_map(|path| path.strip_prefix(&prefix))
        .map(str::to_string)
        .take(TOP_K)
        .collect()
}

/// Each query through brain's search in the one source, with the reranker, as the served search
pub fn search(args: &Running<'_>) -> Result<Searched> {
    args.writer.warm_rerank(WARM);
    let keyword_only = args.writer.searches().keyword_only;
    let filters = Filters {
        source: Some(args.source.to_string()),
        limit: TOP_K,
        vector_wait: args.vector_wait,
        ..Filters::default()
    };
    let mut lists = Vec::new();
    let mut times = Vec::new();
    let mut refused = 0;
    for query in args.queries {
        let start = Instant::now();
        let hits = match search_with(args.config, args.writer, query, &filters, &Access::all()) {
            Ok(found) => found.hits,
            Err(err) if err.downcast_ref::<BadQuery>().is_some() => {
                refused += 1;
                Vec::new()
            }
            Err(err) => return Err(err),
        };
        times.push(start.elapsed().as_secs_f64() * 1000.0);
        lists.push(in_source(
            hits.iter().map(|hit| hit.path.as_str()),
            args.source,
        ));
    }

    Ok(Searched {
        system: System {
            name: BRAIN.to_string(),
            lists,
        },
        times,
        keyword_only: args
            .writer
            .searches()
            .keyword_only
            .saturating_sub(keyword_only),
        refused,
    })
}

/// Pools every system's top 10 for each query and has the command mark each note, one call a query
pub fn judge(queries: &[String], systems: &[System], args: &Judging<'_>) -> Vec<Judged> {
    let at: Vec<usize> = (0..queries.len()).collect();
    each(&at, args.jobs, |&i| {
        let query = &queries[i];
        let mut pool: Vec<String> = Vec::new();
        for path in systems.iter().flat_map(|system| &system.lists[i]) {
            if !pool.contains(path) {
                pool.push(path.clone());
            }
        }
        match judge_one(query, &pool, args) {
            Ok(rel) => Judged {
                query: query.clone(),
                pool: pool.len(),
                relevant: rel.len(),
                rel_paths: rel,
                pool_paths: pool,
                ..Judged::default()
            },
            Err(err) => Judged {
                query: query.clone(),
                error: Some(format!("{err:#}").chars().take(120).collect()),
                ..Judged::default()
            },
        }
    })
}

fn judge_one(query: &str, pool: &[String], args: &Judging<'_>) -> Result<Vec<String>> {
    let notes: Vec<String> = pool
        .iter()
        .enumerate()
        .map(|(n, path)| {
            let text = fs::read(args.root.join(path)).map_or_else(
                |_| "(file not found)".to_string(),
                |bytes| {
                    String::from_utf8_lossy(&bytes)
                        .chars()
                        .take(NOTE_CHARS)
                        .collect()
                },
            );
            format!("[{n}] {path}\n{text}")
        })
        .collect();
    let prompt = format!(
        "Today is {}. A scheduled job in the owner's personal knowledge base searches for \"{query}\" to gather \
context for a briefing or review. Below are the notes the searches returned. Mark each note 1 if it is what \
that job needs for this search, 0 if not. For time words such as today, this week or recent, only notes from \
that period count. Reply with JSON only, mapping each number to 0 or 1.\n\n{}",
        args.today,
        notes.join("\n\n")
    );
    let reply = ask(args.cache, args.command, &prompt)?;
    marked(&reply, pool)
}

/// The pooled paths the reply marks 1, in the order of the pool
fn marked(reply: &str, pool: &[String]) -> Result<Vec<String>> {
    let (Some(start), Some(end)) = (reply.find('{'), reply.rfind('}')) else {
        bail!("the reply holds no JSON object");
    };
    let marks: Map<String, Value> =
        serde_json::from_str(reply.get(start..=end).unwrap_or_default())
            .context("the reply's JSON")?;
    let mut rel = Vec::new();
    for (key, value) in &marks {
        let n: usize = key.trim().parse().context("a mark's key")?;
        let one = match value {
            Value::Number(number) => number.as_f64() == Some(1.0),
            Value::Bool(yes) => *yes,
            Value::String(text) => text.trim() == "1",
            _ => false,
        };
        if one && n < pool.len() {
            rel.push(n);
        }
    }

    rel.sort_unstable();
    rel.dedup();
    Ok(rel.into_iter().map(|n| pool[n].clone()).collect())
}

/// Recall@10 and MRR of each system against the marks, matched to the queries by text. Means are
/// over the queries with at least one relevant note, as in the reference script
pub fn score(queries: &[String], systems: &[System], judged: &[Judged]) -> (Scores, Vec<Case>) {
    let by_query: HashMap<&str, &Judged> = judged
        .iter()
        .rev()
        .map(|row| (row.query.as_str(), row))
        .collect();
    let mut scores = Scores::default();
    let mut sums = vec![(0.0, 0.0); systems.len()];
    let mut cases = Vec::new();
    for (i, query) in queries.iter().enumerate() {
        let mut case = Case {
            query: query.clone(),
            relevant: None,
            systems: Vec::new(),
        };
        let Some(row) = by_query.get(query.as_str()) else {
            scores.unjudged += 1;
            cases.push(case);
            continue;
        };
        if row.error.is_some() {
            scores.errors += 1;
            cases.push(case);
            continue;
        }

        case.relevant = Some(row.rel_paths.len());
        if let Some(brain) = systems.iter().find(|system| system.name == BRAIN) {
            scores.unpooled += brain.lists[i]
                .iter()
                .filter(|path| !row.pool_paths.contains(path))
                .count();
        }

        if row.rel_paths.is_empty() {
            scores.no_relevant += 1;
            cases.push(case);
            continue;
        }

        scores.counted += 1;
        for (system, sum) in systems.iter().zip(&mut sums) {
            let paths = &system.lists[i];
            let found = paths
                .iter()
                .filter(|path| row.rel_paths.contains(path))
                .count();
            let recall = share(found, row.rel_paths.len());
            let rr = paths
                .iter()
                .position(|path| row.rel_paths.contains(path))
                .map_or(0.0, |at| 1.0 / share(at + 1, 1));
            sum.0 += recall;
            sum.1 += rr;
            case.systems.push(CaseScore {
                name: system.name.clone(),
                recall,
                rr,
            });
        }
        cases.push(case);
    }

    let counted = share(scores.counted, 1).max(1.0);
    scores.systems = systems
        .iter()
        .zip(sums)
        .map(|(system, (recall, rr))| SystemScore {
            name: system.name.clone(),
            recall: recall / counted,
            mrr: rr / counted,
        })
        .collect();
    (scores, cases)
}

/// Puts each system's score on its judged row, as the reference script's file has them
pub fn annotate(judged: &mut [Judged], cases: &[Case]) {
    for row in judged.iter_mut() {
        let Some(case) = cases.iter().find(|case| case.query == row.query) else {
            continue;
        };
        for system in &case.systems {
            row.scores.insert(
                system.name.clone(),
                serde_json::json!({ "recall": system.recall, "mrr": system.rr }),
            );
        }
    }
}

pub fn read_judged(path: &Path) -> Result<(Vec<Judged>, String)> {
    let bytes = fs::read(path).with_context(|| {
        format!(
            "read the judgement {}, or judge the pool with --command",
            path.display()
        )
    })?;
    let judged =
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?;
    Ok((judged, history::digest(&bytes)))
}

/// Writes the judgement and returns its sha256
pub fn write_judged(path: &Path, judged: &[Judged]) -> Result<String> {
    let bytes = serde_json::to_vec_pretty(judged)?;
    atomic_write(path, &bytes)?;
    Ok(history::digest(&bytes))
}

pub fn report(
    searched: Searched,
    scores: Scores,
    cases: Vec<Case>,
    set: &str,
    pool: &str,
    source: &str,
    load: Seen,
) -> Report {
    let mut times = searched.times;
    times.sort_by(f64::total_cmp);
    Report {
        ran_at: clock::now_utc(),
        set: set.to_string(),
        pool: pool.to_string(),
        source: source.to_string(),
        scores,
        p50_ms: percentile(&times, 0.5),
        p95_ms: percentile(&times, 0.95),
        keyword_only: searched.keyword_only,
        refused: searched.refused,
        load,
        hits: searched.system.lists,
        cases,
    }
}

pub fn table(report: &Report) -> String {
    let names: Vec<&str> = report
        .scores
        .systems
        .iter()
        .map(|system| system.name.as_str())
        .collect();
    let mut out = format!("{:30} rel  ", "query");
    for name in &names {
        let _ = write!(out, "  {name:>12}");
    }
    out.push('\n');
    for case in &report.cases {
        let head: String = case.query.chars().take(30).collect();
        match case.relevant {
            Some(relevant) if relevant > 0 => {
                let _ = write!(out, "{head:30} {relevant:3}  ");
                for system in &case.systems {
                    let cell = format!("{:.2}/{:.2}", system.recall, system.rr);
                    let _ = write!(out, "  {cell:>12}");
                }
                out.push('\n');
            }
            Some(_) => {
                let _ = writeln!(out, "{head:30}   0");
            }
            None => {
                let _ = writeln!(out, "{head:30} err");
            }
        }
    }

    let scores = &report.scores;
    for system in &scores.systems {
        let _ = writeln!(
            out,
            "{}: mean recall@10 {:.3}, MRR {:.3} over {} queries",
            system.name, system.recall, system.mrr, scores.counted
        );
    }

    let _ = writeln!(
        out,
        "pool {}: {} unjudged, {} failed, {} with no relevant note, {} brain hits outside the pool",
        report.pool, scores.unjudged, scores.errors, scores.no_relevant, scores.unpooled
    );
    let _ = writeln!(
        out,
        "search p50 {:.0} ms, p95 {:.0} ms, keyword only {}, refused {}",
        report.p50_ms, report.p95_ms, report.keyword_only, report.refused
    );
    if scores.unpooled > 0 {
        out.push_str("brain hits outside the pool count as not relevant: judge again with --command to score them\n");
    }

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
    let mut numbers = vec![("queries".to_string(), report.scores.counted as f64)];
    for system in &report.scores.systems {
        numbers.push((format!("{} recall@10", system.name), system.recall));
        numbers.push((format!("{} MRR", system.name), system.mrr));
    }
    numbers.push(("unpooled".to_string(), report.scores.unpooled as f64));
    numbers.push(("p50_ms".to_string(), report.p50_ms));
    numbers.push(("p95_ms".to_string(), report.p95_ms));
    let named: Vec<(&str, f64)> = numbers
        .iter()
        .map(|(name, value)| (name.as_str(), *value))
        .collect();
    let mut entry = Entry::new("queries", &report.set, Some(&report.load), &named);
    entry.pool = Some(report.pool.clone());
    entry
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{config, upkeep::ingest};

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    fn judged(query: &str, pool: &[&str], rel: &[&str]) -> Judged {
        Judged {
            query: query.to_string(),
            pool: pool.len(),
            relevant: rel.len(),
            pool_paths: strings(pool),
            rel_paths: strings(rel),
            ..Judged::default()
        }
    }

    #[test]
    fn recall_at_ten_and_mrr_come_from_the_marks_of_one_pool() {
        let queries = strings(&["kettle", "oven", "shed", "garden"]);
        let brain = System {
            name: BRAIN.to_string(),
            lists: vec![
                strings(&["a.md", "b.md", "c.md"]),
                strings(&["x.md", "y.md"]),
                strings(&["s.md"]),
                strings(&["new.md"]),
            ],
        };
        let other = System {
            name: "other".to_string(),
            lists: vec![
                strings(&["c.md"]),
                strings(&["y.md", "x.md"]),
                strings(&[]),
                strings(&[]),
            ],
        };
        let marks = [
            // Two relevant, brain finds both at 2 and 3, the other system one at 1
            judged("kettle", &["a.md", "b.md", "c.md"], &["b.md", "c.md"]),
            judged("oven", &["x.md", "y.md"], &["y.md"]),
            // Nothing relevant: the query is left out of the means
            judged("shed", &["s.md"], &[]),
        ];
        let (scores, cases) = score(&queries, &[brain, other], &marks);
        assert_eq!(scores.counted, 2);
        assert_eq!(scores.no_relevant, 1);
        assert_eq!(scores.unjudged, 1, "garden has no row");
        assert_eq!(
            scores.unpooled, 0,
            "an unjudged query has no pool to be outside of"
        );
        assert_eq!(
            scores.systems,
            [
                SystemScore {
                    name: BRAIN.to_string(),
                    recall: 1.0,
                    mrr: 0.5,
                },
                SystemScore {
                    name: "other".to_string(),
                    recall: 0.75,
                    mrr: 1.0,
                },
            ]
        );
        assert_eq!(cases[0].systems[1].recall, 0.5);
        assert_eq!(cases[2].relevant, Some(0));
        assert_eq!(cases[3].relevant, None);

        // A brain hit the pool never saw counts as not relevant, and the run says how many
        let moved = System {
            name: BRAIN.to_string(),
            lists: vec![strings(&["new.md", "c.md"])],
        };
        let (scores, _) = score(&queries[..1], &[moved], &marks);
        assert_eq!(scores.unpooled, 1);
        assert_eq!(scores.systems[0].recall, 0.5);
        assert_eq!(scores.systems[0].mrr, 0.5);
    }

    #[test]
    fn other_systems_answers_read_as_paths_inside_the_source() {
        let list = r#"[{"path":"notes/garden/roses.md"},{"file":"b.md"}]"#;
        assert_eq!(
            other_paths(list, "notes").unwrap(),
            ["garden/roses.md", "b.md"]
        );
        let brain = r#"{"hits":[{"path":"notes/a.md"},{"path":"sessions/x.md"}],"reranked":true}"#;
        assert_eq!(other_paths(brain, "notes").unwrap(), ["a.md"]);
        assert_eq!(other_paths("", "notes").unwrap(), Vec::<String>::new());
        assert!(other_paths("3", "notes").is_err());
    }

    #[test]
    fn a_reply_marks_the_pool_by_number() {
        let pool = strings(&["a.md", "b.md", "c.md"]);
        let reply = "Here you go: {\"0\": 0, \"1\": 1, \"2\": \"1\", \"7\": 1}";
        assert_eq!(marked(reply, &pool).unwrap(), ["b.md", "c.md"]);
        assert!(marked("no idea", &pool).is_err());
    }

    struct Notes {
        _dir: tempfile::TempDir,
        root: PathBuf,
        config: Config,
    }

    fn notes() -> Notes {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("notes");
        let data = dir.path().join("data");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&data).unwrap();
        for (name, body) in [
            ("kettle.md", "The invented kettle descales every spring."),
            ("oven.md", "The invented oven bakes the bread."),
            (
                "garden.md",
                "Roses and an invented kettle by the garden wall.",
            ),
        ] {
            fs::write(
                root.join(name),
                format!("---\nname: {name}\n---\n\n{body}\n"),
            )
            .unwrap();
        }
        let config = config::parse(&format!(
            r#"
vault = "{vault}"
data_dir = "{data}"
[[sources]]
name = "notes"
path = "{root}"
glob = "**/*.md"
scope = "global"
read_only = true
"#,
            vault = dir.path().join("vault").display(),
            data = data.display(),
            root = root.display()
        ))
        .unwrap();
        ingest::run(&config).unwrap();
        Notes {
            _dir: dir,
            root,
            config,
        }
    }

    #[test]
    fn a_run_scores_from_a_saved_judgement_with_no_model_and_judges_a_pool_with_one() {
        let notes = notes();
        let writer = Writer::open(&notes.config).unwrap();
        let queries = strings(&["kettle", "bread"]);
        let searched = search(&Running {
            config: &notes.config,
            writer: &writer,
            queries: &queries,
            source: "notes",
            vector_wait: Duration::ZERO,
        })
        .unwrap();
        assert_eq!(searched.system.lists[1], ["oven.md"]);
        let kettle = &searched.system.lists[0];
        assert_eq!(kettle.len(), 2, "{kettle:?}");

        // The saved judgement marks only the garden note relevant for kettle
        let file = notes.config.data_dir.join("judged.json");
        let saved = [
            judged("kettle", &["kettle.md", "garden.md"], &["garden.md"]),
            judged("bread", &["oven.md"], &["oven.md"]),
        ];
        write_judged(&file, &saved).unwrap();
        let (read, pool) = read_judged(&file).unwrap();
        let systems = [searched.system.clone()];
        let (scores, _) = score(&queries, &systems, &read);
        assert_eq!(scores.counted, 2);
        assert_eq!(scores.systems[0].recall, 1.0);
        let garden = kettle.iter().position(|path| path == "garden.md").unwrap();
        let expected = f64::midpoint(1.0 / share(garden + 1, 1), 1.0);
        assert_eq!(scores.systems[0].mrr, expected);

        // A judge command that marks the first pooled note of each query
        let cache = notes.config.data_dir.join("cache");
        let judged = judge(
            &queries,
            &systems,
            &Judging {
                command: "echo '{\"0\": 1}' #",
                cache: &cache,
                jobs: 2,
                root: &notes.root,
                today: "2026-01-01",
            },
        );
        assert_eq!(judged[0].pool_paths, *kettle);
        assert_eq!(judged[0].rel_paths, [kettle[0].clone()]);
        assert_eq!(judged[1].rel_paths, ["oven.md"]);
        let (scores, cases) = score(&queries, &systems, &judged);
        assert_eq!(
            (scores.systems[0].recall, scores.systems[0].mrr),
            (1.0, 1.0)
        );
        let mut judged = judged;
        annotate(&mut judged, &cases);
        assert_eq!(judged[0].scores[BRAIN]["mrr"], 1.0);

        let report = report(
            searched,
            scores,
            cases,
            "set",
            &pool,
            "notes",
            Seen::default(),
        );
        let entry = entry(&report);
        assert_eq!(entry.set, "queries");
        assert_eq!(entry.pool.as_deref(), Some(pool.as_str()));
        assert_eq!(entry.numbers["brain recall@10"], 1.0);
        assert!(table(&report).contains("brain: mean recall@10 1.000, MRR 1.000 over 2 queries"));
    }
}
