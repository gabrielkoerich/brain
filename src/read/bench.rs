//! A generated index at the production host's scale and the search budget test that runs on it. The test is
//! `#[ignore]`, so the default `cargo test` skips it, and the `bench` job runs it in release

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use std::{fs, thread};

use anyhow::Result;
use rusqlite::{Connection, params};

use crate::config::{self, Config};
use crate::ml::device::Device;
use crate::ml::embed::{Embedder, reference_vector};
use crate::ml::rerank::Reranker;
use crate::read::search::{RelatedQuery, related, search_with};
use crate::store::acl::{self, Access};
use crate::store::db::{self, Chunk, Doc, Writer};
use crate::store::filters::Filters;
use crate::store::sqlite;
use crate::text::props::Props;

const MODEL: &str = "bench-model";
const DIM: i32 = 384;

/// Index notes, personal notes and session transcripts, with their chunk counts
pub(crate) struct Scale {
    pub notes: usize,
    pub note_chunks: usize,
    pub personal: usize,
    pub personal_chunks: usize,
    pub sessions: usize,
    pub session_chunks: usize,
}

/// About 8k docs and 120k chunks, three quarters of them in session transcripts
pub(crate) const PRODUCTION: Scale = Scale {
    notes: 6_200,
    note_chunks: 25_000,
    personal: 1_500,
    personal_chunks: 5_000,
    sessions: 300,
    session_chunks: 90_000,
};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        let n = u64::try_from(n).expect("a usize fits in a u64");
        usize::try_from(self.next() % n).expect("the remainder is below n, a usize")
    }

    fn chance(&mut self, per_mille: u64) -> bool {
        self.next() % 1000 < per_mille
    }
}

/// Words drawn as often as they appear in the corpus, so the word and trigram doclists have the
/// sizes of English text
struct Words {
    words: Vec<String>,
    cumulative: Vec<f64>,
}

impl Words {
    #[expect(
        clippy::as_conversions,
        clippy::cast_precision_loss,
        reason = "a word count is far below 2^52, so it converts to f64 exactly"
    )]
    fn new() -> Self {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for word in include_str!("../../tests/fixtures/bench-corpus.md")
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|word| !word.is_empty())
        {
            *counts.entry(word.to_lowercase()).or_default() += 1;
        }
        let mut words = Vec::with_capacity(counts.len());
        let mut cumulative = Vec::with_capacity(counts.len());
        let mut total = 0.0;
        for (word, count) in counts {
            words.push(word);
            total += count as f64;
            cumulative.push(total);
        }
        Self { words, cumulative }
    }

    #[expect(
        clippy::as_conversions,
        clippy::cast_precision_loss,
        reason = "a random u64 scaled to 0 to 1 needs no more than f64 precision"
    )]
    fn pick(&self, rng: &mut Rng) -> &str {
        let total = self.cumulative.last().copied().unwrap_or(1.0);
        let at = (rng.next() as f64 / u64::MAX as f64) * total;
        let i = self.cumulative.partition_point(|c| *c < at);
        &self.words[i.min(self.words.len() - 1)]
    }
}

/// The words the benchmark queries, each with how often in a thousand chunks it appears
const PLANTED: [(&str, u64); 7] = [
    ("invoice", 40),
    ("deploy", 80),
    ("rollback", 20),
    ("garden plan", 15),
    ("build_full_context", 3),
    ("firewall", 10),
    ("transcript", 550),
];

fn chunk_text(rng: &mut Rng, words: &Words, n: usize) -> String {
    let mut out = String::with_capacity(n * 7);
    for at in 0..n {
        if at > 0 {
            out.push(if at % 14 == 0 { '\n' } else { ' ' });
        }
        out.push_str(words.pick(rng));
    }
    for (word, per_mille) in PLANTED {
        if rng.chance(per_mille) {
            let _ = write!(out, " {word}");
        }
    }
    out
}

fn vector(rng: &mut Rng) -> Vec<u8> {
    (0..DIM).map(|_| rng.next().to_le_bytes()[0]).collect()
}

struct Db<'a> {
    conn: &'a Connection,
    rng: &'a mut Rng,
    words: &'a Words,
}

impl Db<'_> {
    fn doc(&mut self, path: &str, scope: &str, project: Option<&str>, kind: &str) -> Result<i64> {
        let day = 1 + self.rng.below(28);
        let month = 1 + self.rng.below(10);
        self.conn.execute(
            "INSERT INTO docs (path, hash, title, type, scope, project, status, created, updated)
             VALUES (?1, 'h', ?1, ?2, ?3, ?4, 'active', ?5, ?5)",
            params![
                path,
                kind,
                scope,
                project,
                format!("2026-{month:02}-{day:02}T00:00:00Z")
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    fn chunks(&mut self, doc_id: i64, n: usize, words: usize) -> Result<Vec<String>> {
        let mut texts = Vec::with_capacity(n);
        for ordinal in 0..n {
            let text = chunk_text(self.rng, self.words, words);
            self.conn.execute(
                "INSERT INTO chunks (doc_id, ordinal, heading, text) VALUES (?1, ?2, NULL, ?3)",
                params![doc_id, i64::try_from(ordinal)?, text],
            )?;
            let id = self.conn.last_insert_rowid();
            self.conn.execute(
                "INSERT INTO vectors (chunk_id, model, dim, vec) VALUES (?1, ?2, ?3, ?4)",
                params![id, MODEL, DIM, vector(self.rng)],
            )?;
            texts.push(text);
        }
        Ok(texts)
    }

    fn links(&mut self, src: i64, docs: i64, db: &str) -> Result<()> {
        for _ in 0..self.rng.below(4) {
            let dst = 1 + self.rng.below(usize::try_from(docs)?);
            self.conn.execute(
                "INSERT OR IGNORE INTO links (src, dst) VALUES (?1, ?2)",
                params![src, format!("{db}:{dst}")],
            )?;
        }
        Ok(())
    }
}

/// Spreads `chunks` over `docs`, a few docs long and most short
fn spread(rng: &mut Rng, docs: usize, chunks: usize) -> Vec<usize> {
    let mut out = vec![1; docs];
    for _ in docs..chunks {
        let at = rng.below(docs).min(rng.below(docs));
        out[at] += 1;
    }
    out
}

fn activate(conn: &Connection) -> Result<()> {
    conn.execute(
        "UPDATE embed_state SET active_model = ?1, active_dim = ?2 WHERE id = 1",
        params![MODEL, DIM],
    )?;
    Ok(())
}

/// A writer would load the vectors of the empty file and never look again, so this opens it bare
fn open(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
    db::migrate(&conn)?;
    Ok(conn)
}

/// Writes the index and the session files of `config` at `scale`. The writer must not be running
pub(crate) fn build(config: &Config, scale: &Scale) -> Result<()> {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let words = Words::new();

    let index = open(&config.index_db())?;
    index.execute_batch("BEGIN")?;
    let mut db = Db {
        conn: &index,
        rng: &mut rng,
        words: &words,
    };
    let note_ids = i64::try_from(scale.notes)?;
    for (at, n) in spread(db.rng, scale.notes, scale.note_chunks)
        .into_iter()
        .enumerate()
    {
        let project = format!("p{}", at % 12);
        let (scope, project) = if at % 3 == 0 {
            ("global", None)
        } else {
            ("project", Some(project.as_str()))
        };
        let id = db.doc(&format!("vault/notes/n{at}.md"), scope, project, "note")?;
        db.chunks(id, n, 160)?;
        db.links(id, note_ids, "index")?;
    }
    let raw = config.raw_dir().join("claude");
    fs::create_dir_all(&raw)?;
    for (at, n) in spread(db.rng, scale.sessions, scale.session_chunks)
        .into_iter()
        .enumerate()
    {
        let project = format!("p{}", at % 12);
        let id = db.doc(
            &format!("sessions/claude/s{at}.md"),
            "project",
            Some(&project),
            "session",
        )?;
        let texts = db.chunks(id, n, 600)?;
        let mut body = String::new();
        for (turn, text) in texts.iter().enumerate() {
            let role = if turn % 2 == 0 { "user" } else { "assistant" };
            let _ = write!(body, "## {role}\n\n{text}\n\n");
        }
        fs::write(raw.join(format!("s{at}.md")), body)?;
    }
    activate(&index)?;
    index.execute_batch("COMMIT")?;

    let personal = open(&config.personal_db())?;
    personal.execute_batch("BEGIN")?;
    let mut db = Db {
        conn: &personal,
        rng: &mut rng,
        words: &words,
    };
    for (at, n) in spread(db.rng, scale.personal, scale.personal_chunks)
        .into_iter()
        .enumerate()
    {
        let scope = if at % 2 == 0 { "personal" } else { "finance" };
        let id = db.doc(&format!("notes/journal/j{at}.md"), scope, None, "note")?;
        db.chunks(id, n, 160)?;
        db.links(id, i64::try_from(scale.personal)?, "personal")?;
    }
    activate(&personal)?;
    personal.execute_batch("COMMIT")?;
    Ok(())
}

/// Embeds queries by hash, and while `busy` is set takes as long as a writer deep in a batch
pub(crate) struct BenchEmbedder {
    busy: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl BenchEmbedder {
    pub(crate) fn new(busy: Arc<AtomicBool>) -> Self {
        Self {
            busy,
            stop: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Embedder for BenchEmbedder {
    fn model_name(&self) -> &str {
        MODEL
    }

    fn dim(&self) -> i32 {
        DIM
    }

    fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<i8>>> {
        let mut out = Vec::with_capacity(texts.len());
        for text in texts {
            // A CPU embedder takes about this long per chunk, all of it on one core
            let start = Instant::now();
            let mut vector = reference_vector(MODEL, text, DIM, Device::Cpu);
            while self.busy.load(Ordering::SeqCst)
                && !self.stop.load(Ordering::SeqCst)
                && start.elapsed() < Duration::from_millis(50)
            {
                vector = reference_vector(MODEL, text, DIM, Device::Cpu);
            }
            out.push(vector);
        }
        Ok(out)
    }

    fn embed_query(&mut self, text: &str) -> Result<Vec<i8>> {
        let start = Instant::now();
        while self.busy.load(Ordering::SeqCst)
            && !self.stop.load(Ordering::SeqCst)
            && start.elapsed() < Duration::from_secs(2)
        {
            thread::sleep(Duration::from_millis(10));
        }
        Ok(reference_vector(MODEL, text, DIM, Device::Cpu))
    }

    fn bind_stop(&mut self, stop: Arc<AtomicBool>) {
        self.stop = stop;
    }
}

pub(crate) fn config_at(root: &Path) -> Config {
    let vault = root.join("vault");
    let notes = root.join("notes");
    let data = root.join("data");
    for dir in [&vault, &notes, &data] {
        fs::create_dir_all(dir).unwrap();
    }
    let text = format!(
        r#"
vault = "{vault}"
data_dir = "{data}"
[[sources]]
name = "vault"
path = "{vault}"
glob = "**/*.md"
scope = "global"
read_only = false
[[sources]]
name = "notes"
path = "{notes}"
glob = "**/*.md"
scope = "personal"
read_only = true
"#,
        vault = vault.display(),
        data = data.display(),
        notes = notes.display(),
    );
    config::parse(&text).unwrap()
}

/// What the issue's acceptance list searches: single words, two words, a phrase, a partial
/// identifier, in each scope
pub(crate) const QUERIES: [(&str, Option<&str>); 12] = [
    ("invoice", None),
    ("invoice", Some("personal")),
    ("invoice", Some("global")),
    ("deploy", None),
    ("deploy rollback", None),
    ("deploy rollback", Some("project")),
    ("\"garden plan\"", None),
    ("firewall", Some("global")),
    ("build_full", None),
    ("search index", None),
    ("transcript", None),
    ("transcript", Some("global")),
];

/// Stage budgets at p95, in ms
pub(crate) const BUDGET: [(&str, u64); 6] = [
    ("fts", 100),
    ("query_vector", 150),
    ("vectors", 100),
    ("fusion", 50),
    ("rerank", 50),
    ("render", 50),
];

/// Who searches, through which path. An agent holds a token for `global` and one project, so the
/// grants narrow every search it makes
#[derive(Clone, Copy, Debug)]
pub(crate) enum Caller {
    Ui,
    Agent,
    Mcp,
    Api,
}

impl Caller {
    pub(crate) const ALL: [Self; 4] = [Self::Ui, Self::Agent, Self::Mcp, Self::Api];

    /// The filters `ui_home`, the MCP `search` tool and `/api/search` build
    fn filters(self, scope: Option<&str>) -> Filters {
        let scope = scope.map(str::to_string);
        match self {
            Self::Ui => Filters {
                scope,
                limit: 20,
                rerank: false,
                evidence: false,
                ..Filters::default()
            },
            Self::Agent | Self::Mcp => Filters {
                scope,
                limit: 10,
                ..Filters::default()
            },
            Self::Api => Filters {
                scope,
                limit: 50,
                ..Filters::default()
            },
        }
    }

    fn access(self) -> Access {
        match self {
            Self::Agent => acl::parse(
                r#"
                [client.agent]
                grants = [
                  { scope = "global", perm = "read" },
                  { scope = "project", project = "p0", perm = "read" },
                ]
                "#,
            )
            .expect("the agent's grants parse")
            .access_for("agent"),
            Self::Ui | Self::Mcp | Self::Api => Access::all(),
        }
    }
}

pub(crate) fn run(
    config: &Config,
    writer: &Writer,
    rounds: usize,
    caller: Caller,
) -> BTreeMap<&'static str, u64> {
    let access = caller.access();
    for _ in 0..rounds {
        for (query, scope) in QUERIES {
            if access.check_filters(scope, None).is_err() {
                continue;
            }
            search_with(config, writer, query, &caller.filters(scope), &access).unwrap();
        }
    }
    writer.searches().p95
}

/// A reranker slower than any budget, so every search that reranks waits out its deadline
pub(crate) struct SlowReranker {
    stop: Arc<AtomicBool>,
}

impl SlowReranker {
    pub(crate) fn new() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Reranker for SlowReranker {
    fn score(&mut self, _query: &str, docs: &[String]) -> Result<Vec<f32>> {
        let start = Instant::now();
        while !self.stop.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(1) {
            thread::sleep(Duration::from_millis(10));
        }
        Ok(vec![0.0; docs.len()])
    }

    fn bind_stop(&mut self, stop: Arc<AtomicBool>) {
        self.stop = stop;
    }
}

/// Session transcripts written through the writer while searches run, so the embedder burns a
/// core and the WAL grows as in a backlog. Dropping it stops the thread
pub(crate) struct Load {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Load {
    pub(crate) fn start(writer: &Writer) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let writer = writer.clone();
        let flag = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            let mut rng = Rng(0x2545_f491_4f6c_dd1d);
            let words = Words::new();
            let mut at = 0;
            while !flag.load(Ordering::SeqCst) {
                let chunks = (0..8)
                    .map(|ordinal| Chunk {
                        ordinal,
                        heading: None,
                        text: chunk_text(&mut rng, &words, 600),
                        start: None,
                    })
                    .collect();
                let path = format!("sessions/claude/load{at}.md");
                let doc = Doc {
                    path: path.clone(),
                    hash: path.clone(),
                    rev: 1,
                    title: path,
                    doc_type: "session".into(),
                    scope: "project".into(),
                    project: Some("p0".into()),
                    status: "active".into(),
                    created: None,
                    updated: None,
                    agent: None,
                    source: None,
                    name: None,
                    always: false,
                    props: Props::default(),
                };
                if writer
                    .upsert_doc(sqlite::Db::Index, doc, chunks, Vec::new())
                    .is_err()
                {
                    return;
                }
                at += 1;
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{env, thread};

    use super::*;
    use crate::store::{sqlite, vector};
    use crate::text::props::Props;

    fn wait_for_vectors(config: &Config) {
        let start = Instant::now();
        let query = reference_vector(MODEL, "x", DIM, Device::Cpu);
        for path in [config.index_db(), config.personal_db()] {
            while vector::knn(&path, &query, &Filters::default(), &Access::all(), 1)
                .unwrap()
                .is_none()
            {
                assert!(
                    start.elapsed() < Duration::from_secs(120),
                    "vectors never loaded"
                );
                thread::sleep(Duration::from_millis(50));
            }
        }
    }

    /**
     * The budget of each search stage at p95 on an index the size of production's, for each caller,
     * with the query vector warm and then with the writer too busy to embed it while it writes. The
     * bounds are production's, so a machine much slower than its 2 cores fails this. Run it with
     * `cargo test --release --lib bench -- --ignored --nocapture`
     **/
    #[test]
    #[ignore = "builds an index at production scale, run it with --release -- --ignored"]
    fn every_search_stage_stays_within_its_budget_at_production_scale() {
        let dir = tempfile::tempdir().unwrap();
        // BRAIN_BENCH_DIR keeps the fixture, to read query plans on it
        let root = env::var_os("BRAIN_BENCH_DIR").map_or(dir.path().to_path_buf(), Into::into);
        let config = config_at(&root);
        let start = Instant::now();
        if !config.index_db().exists() {
            build(&config, &PRODUCTION).unwrap();
        }
        eprintln!("fixture built in {:?}", start.elapsed());
        // Each pass and caller has a writer of its own, so its percentiles cover only its searches
        let pass = |busy: bool, rounds: usize, caller: Caller| {
            let writer = Writer::spawn_configured(
                &config,
                Some(Box::new(BenchEmbedder::new(Arc::new(AtomicBool::new(
                    busy,
                ))))),
                Some(Box::new(SlowReranker::new())),
                None,
            )
            .unwrap();
            wait_for_vectors(&config);
            let load = busy.then(|| Load::start(&writer));
            let p95 = run(&config, &writer, rounds, caller);
            drop(load);
            p95
        };
        let mut over = Vec::new();
        for (name, busy, rounds) in [("first", false, 1), ("warm", false, 3), ("busy", true, 2)] {
            for caller in Caller::ALL {
                let p95 = pass(busy, rounds, caller);
                eprintln!("{name} {caller:?} p95 {p95:?}");
                for (stage, budget) in BUDGET {
                    // Rerank and the session evidence fill what the 500 ms leave on MCP and /api
                    if matches!(caller, Caller::Ui) || !matches!(stage, "rerank" | "render") {
                        let took = p95.get(stage).copied().unwrap_or(0);
                        if took > budget {
                            over.push(format!("{name} {caller:?} {stage} {took} ms > {budget} ms"));
                        }
                    }
                }
                let total = p95.get("total").copied().unwrap_or(0);
                if total > 500 {
                    over.push(format!("{name} {caller:?} total {total} ms > 500 ms"));
                }
            }
        }
        assert!(over.is_empty(), "over budget: {over:?}");
    }

    /// A fixture an older release built splits here, and the slowest write beside the split prints
    fn split_through_the_writer(config: &Config) {
        let pending = |config: &Config| {
            let conn = sqlite::open_reader(&config.index_db()).unwrap();
            conn.query_row(
                "SELECT count(*) FROM sqlite_master WHERE name IN ('fts_split', 'chunks_fts_old')",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
                > 0
        };
        let writer = Writer::spawn_configured(config, None, None, None).unwrap();
        let start = Instant::now();
        let mut slowest = Duration::ZERO;
        let mut at = 0;
        while pending(config) {
            assert!(
                start.elapsed() < Duration::from_mins(20),
                "split never ended"
            );
            let doc = Doc {
                path: format!("vault/split-{at}.md"),
                hash: format!("split-{at}"),
                rev: 1,
                title: format!("split {at}"),
                doc_type: "note".into(),
                scope: "global".into(),
                project: None,
                status: "active".into(),
                created: None,
                updated: None,
                agent: None,
                source: None,
                name: None,
                always: false,
                props: Props::default(),
            };
            let chunk = Chunk {
                ordinal: 0,
                heading: None,
                text: format!("split write {at}"),
                start: None,
            };
            let wrote = Instant::now();
            writer
                .upsert_doc(sqlite::Db::Index, doc, vec![chunk], vec![])
                .unwrap();
            slowest = slowest.max(wrote.elapsed());
            at += 1;
            thread::sleep(Duration::from_millis(50));
        }
        if at > 0 {
            eprintln!(
                "split in {:?}, {at} writes beside it, the slowest {slowest:?}",
                start.elapsed()
            );
        }
    }

    /**
     * The fts stage's p95 for each query and caller, keyword only, so the cost of one word shows
     * apart from the others. It prints and asserts nothing. Run it like the test above
     **/
    #[test]
    #[ignore = "builds an index at production scale, run it with --release -- --ignored"]
    fn fts_p95_of_each_query_at_production_scale() {
        let dir = tempfile::tempdir().unwrap();
        let root = env::var_os("BRAIN_BENCH_DIR").map_or(dir.path().to_path_buf(), Into::into);
        let config = config_at(&root);
        if !config.index_db().exists() {
            build(&config, &PRODUCTION).unwrap();
        }
        split_through_the_writer(&config);
        // The words most chunks hold, then the benchmark's own
        let queries = [
            "the",
            "and",
            "transcript",
            "deploy",
            "invoice",
            "build_full",
        ];
        for caller in [Caller::Api, Caller::Agent] {
            let access = caller.access();
            for query in queries {
                let writer = Writer::reader_only();
                let filters = Filters {
                    rerank: false,
                    evidence: false,
                    ..caller.filters(None)
                };
                for _ in 0..20 {
                    search_with(&config, &writer, query, &filters, &access).unwrap();
                }
                let searches = writer.searches();
                let fts = |stages: &BTreeMap<&str, u64>| stages.get("fts").copied().unwrap_or(0);
                eprintln!(
                    "{caller:?} {query:?} fts p50 {} ms p95 {} ms",
                    fts(&searches.p50),
                    fts(&searches.p95)
                );
            }
        }
    }

    /**
     * `related` for notes with no vectors yet, so the token fallback runs its 64 count lookups on
     * words drawn as often as in English. It prints the p95 and the share of notes that found a
     * similar one, and asserts neither. Run it like the test above
     **/
    #[test]
    #[ignore = "builds an index at production scale, run it with --release -- --ignored"]
    fn related_hit_rate_and_p95_for_notes_without_vectors_at_production_scale() {
        let dir = tempfile::tempdir().unwrap();
        let root = env::var_os("BRAIN_BENCH_DIR").map_or(dir.path().to_path_buf(), Into::into);
        let config = config_at(&root);
        if !config.index_db().exists() {
            build(&config, &PRODUCTION).unwrap();
        }
        // No embedder, so the notes have no vectors and related takes the token fallback
        let writer = Writer::spawn_configured(&config, None, None, None).unwrap();
        let (mut rng, words) = (Rng(0x1234_5678_9abc_def1), Words::new());
        let notes = 20;
        let ids: Vec<i64> = (0..notes)
            .map(|at| {
                // Half are short notes, half are 3000 words that hold mostly common ones
                let size = if at % 2 == 0 { 300 } else { 3000 };
                let doc = Doc {
                    path: format!("vault/related-{at}.md"),
                    hash: format!("related-{at}"),
                    rev: 1,
                    title: format!("related {at}"),
                    doc_type: "note".into(),
                    scope: "global".into(),
                    project: None,
                    status: "active".into(),
                    created: None,
                    updated: None,
                    agent: None,
                    source: None,
                    name: None,
                    always: false,
                    props: Props::default(),
                };
                let chunk = Chunk {
                    ordinal: 0,
                    heading: None,
                    text: chunk_text(&mut rng, &words, size),
                    start: None,
                };
                writer
                    .upsert_doc(sqlite::Db::Index, doc, vec![chunk], vec![])
                    .unwrap()
            })
            .collect();
        let access = Access::all();
        let mut found = 0;
        let mut took: Vec<u128> = ids
            .iter()
            .map(|id| {
                let query = RelatedQuery {
                    id: &format!("index:{id}"),
                    project: None,
                    source: None,
                    limit: 10,
                };
                let start = Instant::now();
                let related = related(&config, &query, &access).unwrap();
                let ms = start.elapsed().as_millis();
                // The notes of this loop share words with each other, so only an older note counts
                if related
                    .similar
                    .iter()
                    .any(|s| !s.path.starts_with("vault/related-"))
                {
                    found += 1;
                }
                ms
            })
            .collect();
        took.sort_unstable();
        let p95 = took[took.len() * 95 / 100];
        eprintln!("related p95 {p95} ms, hit rate {found}/{notes}");
    }
}
