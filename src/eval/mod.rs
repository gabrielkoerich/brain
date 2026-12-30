pub mod codemap;
pub mod copy;
pub mod debug;
pub mod history;
pub mod index;
pub mod judge;
pub mod locomo;
pub mod longmemeval;
pub mod lost;
pub mod memory;
pub mod newest;
pub mod preflight;
pub mod protocol;
pub mod queries;
pub mod sessions;

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::clock;
use crate::config::Config;
use crate::eval::newest::Pair;
use crate::read::search::search_with;
use crate::store::acl::Access;
use crate::store::db::Writer;
use crate::store::filters::{Ask, DETAILED_HITS, Filters, QUERY_VECTOR_WAIT};
use crate::text::operators::DocFilter;

/// recall and MRR are measured over this many hits, so the report is recall@10
const TOP_K: usize = 10;
/// How long the eval waits for a cold reranker load, which is far longer than the query budget
const WARM: Duration = Duration::from_secs(120);
/// How long a search of `brain eval locomo` and `brain eval longmemeval` waits for its query
/// vector, so a run scores the search and not the load of the machine. `--live-wait` restores
/// the wait of the served path
pub const EVAL_VECTOR_WAIT: Duration = Duration::from_secs(30);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Suite {
    #[serde(default)]
    pub thresholds: Thresholds,
    #[serde(default, rename = "queries")]
    pub cases: Vec<Case>,
    /// Old and new statements with a question, which `newest` runs on a fresh index
    #[serde(default)]
    pub pairs: Vec<Pair>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Thresholds {
    pub recall: Option<f64>,
    pub mrr: Option<f64>,
    pub p95_ms: Option<f64>,
    /// The least share of the pairs whose new statement must rank first
    pub newest_first: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub query: String,
    /// Doc paths the query must find. An empty list means it must return nothing
    #[serde(default)]
    pub expect: Vec<String>,
    pub scope: Option<String>,
    pub project: Option<String>,
    pub source: Option<String>,
    #[serde(rename = "type")]
    pub doc_type: Option<String>,
    pub status: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Report {
    pub engine: String,
    pub queries: usize,
    pub recall: f64,
    pub mrr: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub cases: Vec<CaseReport>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CaseReport {
    pub query: String,
    pub expect: Vec<String>,
    pub hits: Vec<String>,
    pub recall: f64,
    /// Reciprocal rank of the first expected path, absent when nothing was expected
    pub rr: Option<f64>,
    pub ms: f64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Outcome {
    pub ran_at: String,
    pub reports: Vec<Report>,
    pub failures: Vec<String>,
    /// The pairs of the file, which the CLI runs on a fresh index of its own
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest: Option<newest::Report>,
}

impl Case {
    fn filters(&self) -> Filters {
        Filters {
            hide_agents: Vec::new(),
            reviews: false,
            scope: self.scope.clone(),
            project: self.project.clone(),
            source: self.source.clone(),
            doc_type: self.doc_type.clone(),
            status: self.status.clone(),
            boost_project: None,
            limit: TOP_K,
            rerank: true,
            ops: DocFilter::default(),
            evidence: true,
            vector_wait: QUERY_VECTOR_WAIT,
            detailed: DETAILED_HITS,
            debug: Ask::default(),
        }
    }
}

/// Searches through a writer with no models, so the eval is keyword only. `brain eval` calls
/// `run_with` with the embedding writer instead, which is the path the server runs
pub fn run(config: &Config, file: &Path) -> Result<Outcome> {
    let writer = Writer::open(config)?;
    run_with(config, &writer, file)
}

pub fn run_with(config: &Config, writer: &Writer, file: &Path) -> Result<Outcome> {
    let text =
        fs::read_to_string(file).with_context(|| format!("failed to read {}", file.display()))?;
    run_text(config, writer, &file.display().to_string(), &text)
}

pub fn parse(name: &str, text: &str) -> Result<Suite> {
    toml::from_str(text).with_context(|| format!("invalid query file {name}"))
}

/// `run_with` on a query file the caller already read, `name` naming it in errors. It runs the
/// queries and leaves the pairs to `newest::run`, which needs no index of the caller
pub fn run_text(config: &Config, writer: &Writer, name: &str, text: &str) -> Result<Outcome> {
    let suite = parse(name, text)?;
    if suite.cases.is_empty() {
        bail!("{name} has no queries");
    }

    // A cold model load is longer than the rerank budget, so warm it before timing the cases
    writer.warm_rerank(WARM);
    let brain = measure("brain", &suite.cases, |case| {
        let hits = search_with(config, writer, &case.query, &case.filters(), &Access::all())?;
        Ok(hits.hits.into_iter().map(|hit| hit.path).collect())
    })?;

    let reports = vec![brain];
    let failures = check(&suite.thresholds, &reports[0]);
    let outcome = Outcome {
        ran_at: clock::now_utc(),
        reports,
        failures,
        newest: None,
    };
    save(config, &outcome)?;
    Ok(outcome)
}

pub fn last_path(config: &Config) -> PathBuf {
    config.data_dir.join("eval.json")
}

pub fn save(config: &Config, outcome: &Outcome) -> Result<()> {
    let path = last_path(config);
    let parent = path.parent().context("eval path has no parent")?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let tmp = parent.join("eval.json.tmp");
    let json = serde_json::to_vec_pretty(outcome).context("serialize eval")?;
    {
        let mut file = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        file.write_all(&json)
            .with_context(|| format!("write {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("sync {}", tmp.display()))?;
    }
    fs::rename(&tmp, &path).with_context(|| format!("replace {}", path.display()))?;
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

pub fn last(config: &Config) -> Result<Option<Outcome>> {
    let path = last_path(config);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid eval report {}", path.display()))
            .map(Some),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("read {}", path.display())),
    }
}

fn measure(
    engine: &str,
    cases: &[Case],
    mut hits_for: impl FnMut(&Case) -> Result<Vec<String>>,
) -> Result<Report> {
    let mut reports = Vec::new();
    let mut recalls = Vec::new();
    let mut rrs = Vec::new();
    let mut times = Vec::new();
    for case in cases {
        let start = Instant::now();
        let mut hits = hits_for(case)?;
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        hits.truncate(TOP_K);
        let (recall, rr) = score(&case.expect, &hits);
        recalls.push(recall);
        if let Some(rr) = rr {
            rrs.push(rr);
        }

        times.push(ms);
        reports.push(CaseReport {
            query: case.query.clone(),
            expect: case.expect.clone(),
            hits,
            recall,
            rr,
            ms,
        });
    }

    times.sort_by(f64::total_cmp);
    Ok(Report {
        engine: engine.to_string(),
        queries: cases.len(),
        recall: mean(&recalls),
        mrr: mean(&rrs),
        p50_ms: percentile(&times, 0.5),
        p95_ms: percentile(&times, 0.95),
        cases: reports,
    })
}

/// Recall over the expected paths, and the reciprocal rank of the first one that was found. A case
/// that expects nothing scores 1.0 when the search is empty and has no rank to report
#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "ranks and counts are far below 2^52, so they convert to f64 exactly"
)]
pub(crate) fn score(expect: &[String], hits: &[String]) -> (f64, Option<f64>) {
    if expect.is_empty() {
        return (if hits.is_empty() { 1.0 } else { 0.0 }, None);
    }

    let found = expect.iter().filter(|path| hits.contains(path)).count();
    let rank = hits.iter().position(|path| expect.contains(path));
    let rr = rank.map_or(0.0, |rank| 1.0 / (rank as f64 + 1.0));
    (found as f64 / expect.len() as f64, Some(rr))
}

fn check(thresholds: &Thresholds, report: &Report) -> Vec<String> {
    let mut failures = Vec::new();
    for (name, value, min) in [
        ("recall", report.recall, thresholds.recall),
        ("mrr", report.mrr, thresholds.mrr),
    ] {
        if let Some(min) = min
            && value < min
        {
            failures.push(format!("{name} {value:.3} is below {min:.3}"));
        }
    }

    if let Some(max) = thresholds.p95_ms
        && report.p95_ms > max
    {
        failures.push(format!("p95 {:.1} ms is above {max:.1} ms", report.p95_ms));
    }

    failures
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "a slice length is far below 2^52, so it converts to f64 exactly"
)]
fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }

    values.iter().sum::<f64>() / values.len() as f64
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the rank is a whole number from 1 to the slice length"
)]
fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }

    let rank = (q * sorted.len() as f64).ceil().max(1.0) as usize;
    sorted[rank.min(sorted.len()) - 1]
}

fn hash(parts: &[&str]) -> String {
    let mut digest = Sha256::new();
    for part in parts {
        digest.update(part.as_bytes());
        digest.update([0]);
    }
    format!("{:x}", digest.finalize())
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::path::PathBuf;
    use std::string;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::ml::rerank::Reranker;
    use crate::{config, read::search, upkeep::ingest};

    const QUERIES: &str = r#"
[thresholds]
recall = 0.8
mrr = 0.9
p95_ms = 2000.0

[[queries]]
query = "café"
expect = ["vault/shop/cafe.md"]

[[queries]]
query = "build_full_context"
project = "shop"
expect = ["vault/shop/context.md"]

[[queries]]
query = "queijo"
expect = ["vault/shop/cafe.md", "vault/shop/context.md"]

[[queries]]
query = "xylophone"
expect = []
"#;

    struct Tree {
        _dir: tempfile::TempDir,
        config: Config,
        file: PathBuf,
    }

    impl Tree {
        fn new(queries: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let vault = dir.path().join("vault");
            let data = dir.path().join("data");
            fs::create_dir_all(&data).unwrap();
            write(
                &vault.join("shop/cafe.md"),
                "---\nname: cafe\nproject: shop\nscope: project\n---\n\nTomei café com pão de queijo.\n",
            );
            write(
                &vault.join("shop/context.md"),
                "---\nname: context\nproject: shop\nscope: project\n---\n\nThe helper `build_full_context` assembles the prompt.\n",
            );
            // Two notes on one term, so a case can pool more than one hit and reach the reranker
            write(
                &vault.join("shop/pangolin-a.md"),
                "---\nname: pangolin-a\nproject: shop\nscope: project\n---\n\nA pangolin, alpha.\n",
            );
            write(
                &vault.join("shop/pangolin-b.md"),
                "---\nname: pangolin-b\nproject: shop\nscope: project\n---\n\nA pangolin, bravo.\n",
            );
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
            ingest::run(&config).unwrap();
            let file = dir.path().join("queries.toml");
            fs::write(&file, queries).unwrap();
            Self {
                _dir: dir,
                config,
                file,
            }
        }

        fn run(&self) -> Outcome {
            run(&self.config, &self.file).unwrap()
        }
    }

    struct Counting(Arc<AtomicUsize>);

    impl Reranker for Counting {
        fn score(&mut self, _query: &str, docs: &[String]) -> Result<Vec<f32>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(vec![0.5; docs.len()])
        }
    }

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn the_fixture_set_gives_known_recall_and_mrr() {
        let outcome = Tree::new(QUERIES).run();
        let report = &outcome.reports[0];
        assert_eq!(report.engine, "brain");
        assert_eq!(report.queries, 4);
        // Three queries find every expected path, one finds one of two
        assert_eq!(report.recall, 0.875);
        assert_eq!(report.mrr, 1.0);
        assert_eq!(report.cases[2].recall, 0.5);
        // A query that must return nothing has no rank to score
        assert_eq!(report.cases[3].rr, None);
        assert_eq!(report.cases[3].hits, Vec::<String>::new());
        assert!(report.p50_ms <= report.p95_ms);
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
    }

    #[test]
    fn a_hit_on_a_query_that_must_return_nothing_scores_zero() {
        let outcome = Tree::new(
            r#"
[[queries]]
query = "café"
expect = []
"#,
        )
        .run();
        assert_eq!(outcome.reports[0].recall, 0.0);
        assert_eq!(outcome.reports[0].mrr, 0.0);
    }

    #[test]
    fn a_metric_below_its_threshold_is_a_failure() {
        let outcome = Tree::new(
            r#"
[thresholds]
recall = 1.0
p95_ms = 0.0

[[queries]]
query = "café"
expect = ["vault/shop/cafe.md", "vault/shop/context.md"]
"#,
        )
        .run();
        assert_eq!(outcome.failures.len(), 2, "{:?}", outcome.failures);
        assert!(outcome.failures[0].contains("recall 0.500"));
        assert!(outcome.failures[1].contains("p95"));
    }

    #[test]
    fn an_empty_or_invalid_query_file_is_an_error() {
        let tree = Tree::new("");
        assert!(run(&tree.config, &tree.file).is_err());
        assert!(run(&tree.config, Path::new("nope.toml")).is_err());
        let bad = Tree::new("[[queries]]\nquery = \"a\"\nnonsense = 1\n");
        assert!(run(&bad.config, &bad.file).is_err());
    }

    #[test]
    fn the_eval_reranks_through_the_writer_it_is_given() {
        let tree = Tree::new(
            r#"
[[queries]]
query = "pangolin"
expect = ["vault/shop/pangolin-a.md", "vault/shop/pangolin-b.md"]
"#,
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let writer = Writer::spawn_with(
            &tree.config.index_db(),
            &tree.config.personal_db(),
            None,
            Some(Box::new(Counting(Arc::clone(&calls)))),
            None,
        )
        .unwrap();
        let outcome = run_with(&tree.config, &writer, &tree.file).unwrap();
        assert_eq!(outcome.reports[0].recall, 1.0);
        // The warm-up, then the case, which pools two hits
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        drop(writer);
        assert_eq!(tree.run().reports[0].recall, 1.0);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "a writer with no reranker must not rerank"
        );
    }

    #[test]
    fn the_rank_of_the_first_expected_path_sets_the_reciprocal_rank() {
        let expect = ["b.md".to_string()];
        let hits = ["a.md".to_string(), "b.md".to_string()];
        assert_eq!(score(&expect, &hits), (1.0, Some(0.5)));
        assert_eq!(score(&expect, &hits[..1]), (0.0, Some(0.0)));
    }

    #[test]
    fn percentiles_take_the_nearest_rank() {
        let times = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(percentile(&times, 0.5), 2.0);
        assert_eq!(percentile(&times, 0.95), 4.0);
        assert_eq!(percentile(&[], 0.95), 0.0);
    }

    #[test]
    fn run_writes_the_report_next_to_the_index() {
        let tree = Tree::new(QUERIES);
        assert!(last(&tree.config).unwrap().is_none());
        let outcome = tree.run();
        let saved = last(&tree.config).unwrap().unwrap();
        assert_eq!(saved.reports[0].recall, outcome.reports[0].recall);
        assert_eq!(saved.ran_at, outcome.ran_at);
        assert!(saved.ran_at.ends_with('Z'), "{}", saved.ran_at);
    }

    /// The two turns that answer each multi-turn case sit in the middle of a session long enough
    /// to split into several chunks, and the distilled note kept the outcome but lost the reason
    fn with_port_session(tree: &Tree) {
        let filler = "lorem ipsum dolor sit amet consectetur adipiscing elit ".repeat(20);
        let mut raw = String::from(
            "---\nname: port\ntitle: brain port\ntype: session\nscope: project\nproject: shop\nstatus: active\nsource: \"claude:session/port\"\nagent: claude\n---\n\n# brain port\n",
        );
        let pair = [
            "Which port should brain listen on?",
            "brain listens on port 7411.",
            "Port 7411 clashes with the metrics dashboard, move brain.",
            "Moved brain to port 7420.",
        ];
        let turns = (0..8)
            .map(|i| format!("turn{i} {filler}"))
            .chain(pair.iter().map(string::ToString::to_string))
            .chain((12..20).map(|i| format!("turn{i} {filler}")));
        for (i, text) in turns.enumerate() {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            let _ = write!(raw, "\n## {role}\n\n{text}\n");
        }
        write(&tree.config.raw_dir().join("claude/2026-10/port.md"), &raw);
        write(
            &tree.config.vault.join("shop/brain-port.md"),
            "---\nname: brain-port\nproject: shop\nscope: project\ntype: learning\nsource: \"claude:session/port#L20-30\"\n---\n\nbrain listens on port 7420.\n",
        );
        ingest::run(&tree.config).unwrap();
    }

    const MULTI_TURN: &[(&str, &[&str])] = &[
        (
            "7411 clashes shop dashboard",
            &["sessions/claude/2026-10/port.md"],
        ),
        ("brain port 7420", &["vault/shop/brain-port.md"]),
        ("move brain port 7411", &["sessions/claude/2026-10/port.md"]),
    ];

    fn multi_turn_queries(source: Option<&str>) -> String {
        let mut out = String::new();
        for (query, expect) in MULTI_TURN {
            let _ = write!(out, "[[queries]]\nquery = {query:?}\nexpect = {expect:?}\n");
            if let Some(source) = source {
                let _ = writeln!(out, "source = {source:?}");
            }
        }
        out
    }

    #[test]
    fn raw_passages_recall_at_least_as_much_as_distilled_notes_alone() {
        let tree = Tree::new(&multi_turn_queries(Some("vault")));
        with_port_session(&tree);
        let distilled = tree.run().reports.remove(0);
        fs::write(&tree.file, multi_turn_queries(None)).unwrap();
        let raw = tree.run().reports.remove(0);
        assert!(raw.recall >= distilled.recall, "{raw:?} {distilled:?}");
        assert_eq!(raw.recall, 1.0, "{raw:?}");
        assert!(distilled.recall < 1.0, "{distilled:?}");

        let writer = Writer::open(&tree.config).unwrap();
        // Full detail serves the turns around every raw hit
        let filters = Filters {
            detailed: search::detailed(Some("full"), Filters::default().limit).unwrap(),
            ..Filters::default()
        };
        for (query, _) in MULTI_TURN {
            let found =
                search_with(&tree.config, &writer, query, &filters, &Access::all()).unwrap();
            for hit in found
                .hits
                .iter()
                .filter(|hit| hit.path.starts_with("sessions/"))
            {
                let evidence = hit.evidence.as_ref().expect("a raw hit has evidence");
                assert!(
                    evidence.before.is_some() && evidence.after.is_some(),
                    "{query}: {evidence:?}"
                );
                assert_eq!(evidence.distilled.len(), 1, "{query}: {evidence:?}");
            }
        }
    }
}
