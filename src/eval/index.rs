//! The index an eval searches: built in a temporary folder, or kept in `--index <dir>` between
//! runs, so a rerun whose key matches skips the ingest and the embedding and goes to the searches

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use crate::config::{self, Config};
use crate::eval::hash;
use crate::store::acl::Access;
use crate::store::db::Writer;
use crate::store::filters::Filters;
use crate::store::sqlite::{self, MIGRATIONS};
use crate::text::chunk::{CHUNK_OVERLAP, CHUNK_TOKENS};
use crate::text::fsio::atomic_write;
use crate::vault::edit::TRASH;
use crate::{
    clock,
    ml::embed,
    store::{jobs, vector},
    upkeep::ingest,
};

/**
 * How `locomo::write_archives` turns the dataset into documents. Bump it by hand when the files it
 * writes change, since a kept index then holds the old ones. The test
 * `the_documents_of_each_fixture_change_only_with_their_version` hashes the files and fails when
 * they change without the bump
 **/
pub const LOCOMO_DOCUMENTS: u32 = 1;
/// The same for `longmemeval::write_archives`
pub const LONGMEMEVAL_DOCUMENTS: u32 = 1;

/// The key of a kept index, at the top of its folder. It is written last, so a build that was
/// killed leaves none
const KEY_FILE: &str = "index.json";
/// How often the eval looks whether the vectors are loaded
const STORE_POLL: Duration = Duration::from_millis(50);
/// How often the eval checks whether every chunk has its vector
const VECTOR_POLL: Duration = Duration::from_secs(5);

/// What a kept index must hold. Two runs with the same key ingest and embed the same documents
/// into the same vectors, so the second can search the first one's index
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Key {
    /// `locomo` or `longmemeval`
    pub set: String,
    /// The sha256 of the dataset file
    pub dataset: String,
    /// The part of the dataset that is ingested, from `selection`
    pub selection: String,
    /// What every vector records, `embed::MODEL_NAME` and `embed::MODEL_DIM`
    pub model: String,
    pub dim: i32,
    pub chunker: String,
    /// The number of migrations the index has run
    pub schema: usize,
    /// `LOCOMO_DOCUMENTS` or `LONGMEMEVAL_DOCUMENTS`
    pub documents: u32,
}

impl Key {
    pub fn new(set: &str, dataset: &str, selection: String, documents: u32) -> Self {
        Self {
            set: set.to_string(),
            dataset: dataset.to_string(),
            selection,
            model: embed::MODEL_NAME.to_string(),
            dim: embed::MODEL_DIM,
            chunker: format!("{CHUNK_TOKENS} tokens, {CHUNK_OVERLAP} overlap"),
            schema: MIGRATIONS.len(),
            documents,
        }
    }

    /// The parts that are not those of `kept`, by the name a person reads
    fn differs(&self, kept: &Self) -> Vec<&'static str> {
        [
            (
                "dataset",
                self.set != kept.set || self.dataset != kept.dataset,
            ),
            ("selection", self.selection != kept.selection),
            ("model", self.model != kept.model || self.dim != kept.dim),
            ("chunker", self.chunker != kept.chunker),
            ("schema", self.schema != kept.schema),
            ("document form", self.documents != kept.documents),
        ]
        .into_iter()
        .filter_map(|(name, differs)| differs.then_some(name))
        .collect()
    }
}

/// The selection part of a key: what the flags asked for, and the ids it came to, in order
pub fn selection(label: &str, ids: &[&str]) -> String {
    let digest = hash(ids);
    format!(
        "{label}, {} ids, {}",
        ids.len(),
        digest.get(..16).unwrap_or(&digest)
    )
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Rebuild {
    /// Only when the folder does not hold what the key asks for
    #[default]
    Stale,
    /// `--index-rebuild`
    Always,
}

/// `--index` and `--index-rebuild`. With no folder the index is temporary
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub dir: Option<PathBuf>,
    pub rebuild: Rebuild,
}

/// Where an eval's index comes from and how it is opened
pub struct Source<'a> {
    pub options: &'a Options,
    /// The writer of the index. A run opens the one the server runs, a test one with no model files
    pub writer: &'a dyn Fn(&Config) -> Result<Writer>,
    /// How long the embedding may take, and the load of the vectors after it
    pub vectors_within: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Built,
    Reused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Counts {
    docs: i64,
    chunks: i64,
    /// Vectors of the key's model, counted only while that model is the active one
    vectors: i64,
}

/// What the key file holds
#[derive(Debug, Serialize, Deserialize)]
struct Kept {
    key: Key,
    #[serde(flatten)]
    counts: Counts,
    built_at: String,
    ingest_secs: f64,
}

/// The index a run searched, which the report and the debug log header carry. A run on a reused
/// index spent no time on ingest, so its wall time does not compare with a run that built one
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Used {
    pub state: State,
    /// `--index`, absent for a temporary folder
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    pub key: Key,
    pub docs: i64,
    pub chunks: i64,
    pub vectors: i64,
    pub built_at: String,
    /// Seconds this run spent writing, ingesting and embedding the documents, 0 on a reused index
    pub ingest_secs: f64,
    /// Why a folder that held something was built again
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebuilt: Option<String>,
}

/// An open index. The writer drops before the temporary folder it writes to
pub struct Opened {
    pub config: Config,
    pub writer: Writer,
    pub used: Used,
    _temp: Option<TempDir>,
}

enum Plan {
    Build,
    Reuse(Kept),
    Rebuild(String),
}

/// True for a folder that is absent or holds only what earlier rebuilds moved aside
fn is_empty(dir: &Path) -> Result<bool> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(true),
        Err(err) => return Err(err).with_context(|| format!("read {}", dir.display())),
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("read {}", dir.display()))?;
        if entry.file_name() != TRASH {
            return Ok(false);
        }
    }
    Ok(true)
}

fn index_db(dir: &Path) -> PathBuf {
    dir.join("data").join("index.db")
}

fn counts(index_db: &Path, key: &Key) -> Result<Counts> {
    let conn = sqlite::reader(index_db)?;
    let (docs, chunks, _) = jobs::index_counts(&conn)?;
    // A model that is not the active one is not searched, so its vectors do not count
    let vectors = conn.query_row(
        "SELECT count(*) FROM vectors v, embed_state s
         WHERE s.id = 1 AND v.model = s.active_model AND v.dim = s.active_dim
           AND v.model = ?1 AND v.dim = ?2",
        (&key.model, key.dim),
        |row| row.get(0),
    )?;
    Ok(Counts {
        docs,
        chunks,
        vectors,
    })
}

fn plan(dir: &Path, key: &Key, rebuild: Rebuild) -> Result<Plan> {
    if is_empty(dir)? {
        return Ok(Plan::Build);
    }
    if rebuild == Rebuild::Always {
        return Ok(Plan::Rebuild("--index-rebuild asks for it".to_string()));
    }
    let path = dir.join(KEY_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Ok(Plan::Rebuild(
                "it has no key, so its last build did not finish".to_string(),
            ));
        }
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    let Ok(kept) = serde_json::from_slice::<Kept>(&bytes) else {
        return Ok(Plan::Rebuild("its key cannot be read".to_string()));
    };
    let differs = key.differs(&kept.key);
    if !differs.is_empty() {
        return Ok(Plan::Rebuild(format!(
            "the {} changed",
            differs.join(" and the ")
        )));
    }
    Ok(match counts(&index_db(dir), key) {
        Ok(found) if found == kept.counts => Plan::Reuse(kept),
        Ok(found) => Plan::Rebuild(format!(
            "it holds {} docs, {} chunks and {} vectors of {}, and its key recorded {}, {} and {}",
            found.docs,
            found.chunks,
            found.vectors,
            key.model,
            kept.counts.docs,
            kept.counts.chunks,
            kept.counts.vectors
        )),
        Err(err) => Plan::Rebuild(format!("its index cannot be read: {err:#}")),
    })
}

/// Moves what the folder holds into a new folder under its `.trash`, as a deleted note moves, and
/// returns that folder. Nothing is deleted: the owner empties `.trash`
#[expect(
    clippy::maybe_infinite_iter,
    reason = "the trash holds finitely many folders, so a free name turns up"
)]
fn move_aside(dir: &Path) -> Result<PathBuf> {
    // A run that has the index open holds this lock, and its files must stay where they are
    let lock = index_db(dir)
        .parent()
        .filter(|data| data.exists())
        .map(|_| sqlite::lock_writer(&index_db(dir)))
        .transpose()?;
    let trash = dir.join(TRASH);
    let stamp = clock::now_utc().replace(':', "-");
    let first = trash.join(&stamp);
    let dest = if first.exists() {
        (2..)
            .map(|n| trash.join(format!("{stamp}-{n}")))
            .find(|candidate| !candidate.exists())
            .unwrap_or(first)
    } else {
        first
    };
    fs::create_dir_all(&dest).with_context(|| format!("create {}", dest.display()))?;
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry.with_context(|| format!("read {}", dir.display()))?;
        if entry.file_name() != TRASH {
            fs::rename(entry.path(), dest.join(entry.file_name()))
                .with_context(|| format!("move {} aside", entry.path().display()))?;
        }
    }
    drop(lock);
    Ok(dest)
}

/// A vault and a data folder under `root`, so the sessions source lands in `root/data/raw`
pub fn temp_config(root: &Path) -> Result<Config> {
    let vault = root.join("vault");
    let data = root.join("data");
    for dir in [&vault, &data] {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let quoted = |path: &Path| format!("{:?}", path.display().to_string());
    config::parse(&format!(
        "vault = {vault}\ndata_dir = {data}\n[[sources]]\nname = \"vault\"\npath = {vault}\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n",
        vault = quoted(&vault),
        data = quoted(&data),
    ))
}

pub fn wait_for_vectors(config: &Config, within: Duration) -> Result<()> {
    let started = Instant::now();
    let mut said = Instant::now();
    loop {
        let conn = sqlite::reader(&config.index_db())?;
        let (_, chunks, share) = jobs::index_counts(&conn)?;
        if share.unwrap_or(0.0) >= 1.0 {
            return Ok(());
        }
        if started.elapsed() > within {
            bail!(
                "only {:.0}% of {chunks} chunks have a vector after {}s",
                share.unwrap_or(0.0) * 100.0,
                within.as_secs()
            );
        }
        if said.elapsed() > Duration::from_secs(30) {
            eprintln!(
                "eval: {:.0}% of {chunks} chunks embedded",
                share.unwrap_or(0.0) * 100.0
            );
            said = Instant::now();
        }
        thread::sleep(VECTOR_POLL);
    }
}

/// Waits until a search scans the vectors. The writer loads them on a thread of its own when it
/// opens a kept index, and a search that runs before that load lands ranks on keywords alone
fn wait_for_store(config: &Config, dim: i32, within: Duration) -> Result<()> {
    let query = vec![1_i8; usize::try_from(dim).context("the vector dimension")?];
    let started = Instant::now();
    while vector::knn(
        &config.index_db(),
        &query,
        &Filters::default(),
        &Access::all(),
        1,
    )?
    .is_none()
    {
        if started.elapsed() > within {
            bail!(
                "the vectors of {} were not loaded after {} s",
                config.index_db().display(),
                within.as_secs()
            );
        }
        thread::sleep(STORE_POLL);
    }
    Ok(())
}

/// Opens the index of `key`: the one `--index` keeps when it holds exactly that, else a new one,
/// which `documents` fills with the dataset's files. Says in one line which it was
pub fn open(
    source: &Source<'_>,
    key: Key,
    documents: &dyn Fn(&Config) -> Result<usize>,
) -> Result<Opened> {
    let (temp, dir) = if let Some(dir) = &source.options.dir {
        (None, dir.clone())
    } else {
        let temp = tempfile::tempdir().context("create the eval folder")?;
        let dir = temp.path().to_path_buf();
        (Some(temp), dir)
    };
    let shown = if temp.is_some() {
        "a temporary folder".to_string()
    } else {
        dir.display().to_string()
    };
    let (kept, rebuilt) = match plan(&dir, &key, source.options.rebuild)? {
        Plan::Build => (None, None),
        Plan::Reuse(kept) => (Some(kept), None),
        Plan::Rebuild(why) => {
            let aside = move_aside(&dir)?;
            eprintln!(
                "index: rebuilding {shown}: {why}. Its old contents are in {}",
                aside.display()
            );
            (None, Some(why))
        }
    };
    let config = temp_config(&dir)?;
    let (state, kept, writer) = if let Some(kept) = kept {
        (State::Reused, kept, (source.writer)(&config)?)
    } else {
        let started = Instant::now();
        let written = documents(&config)?;
        eprintln!("{}: {written} sessions written, ingesting", key.set);
        let writer = (source.writer)(&config)?;
        ingest::ingest(&config, &writer)?;
        wait_for_vectors(&config, source.vectors_within)?;
        let kept = Kept {
            counts: counts(&config.index_db(), &key)?,
            key,
            built_at: clock::now_utc(),
            ingest_secs: started.elapsed().as_secs_f64(),
        };
        if kept.counts.vectors == 0 {
            bail!(
                "the index holds no vector of {}, so it cannot be searched as the server searches",
                kept.key.model
            );
        }
        // Last, so a run killed before here leaves no key and the next run builds again
        if temp.is_none() {
            let json = serde_json::to_vec_pretty(&kept).context("serialize the index key")?;
            atomic_write(&dir.join(KEY_FILE), &json)?;
        }
        (State::Built, kept, writer)
    };
    wait_for_store(&config, kept.key.dim, source.vectors_within)?;
    let Counts {
        docs,
        chunks,
        vectors,
    } = kept.counts;
    match state {
        State::Built => eprintln!(
            "index: built in {shown} ({docs} docs, {vectors} vectors, {:.0} s)",
            kept.ingest_secs
        ),
        State::Reused => eprintln!("index: reused from {shown} ({docs} docs, {vectors} vectors)"),
    }
    Ok(Opened {
        config,
        writer,
        used: Used {
            state,
            dir: source.options.dir.as_ref().map(|_| shown),
            key: kept.key,
            docs,
            chunks,
            vectors,
            built_at: kept.built_at,
            ingest_secs: if state == State::Built {
                kept.ingest_secs
            } else {
                0.0
            },
            rebuilt,
        },
        _temp: temp,
    })
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;
    use serde_json::{Value, json};
    use sha2::{Digest as _, Sha256};

    use super::*;
    use crate::eval::debug::{Log, Paths, Start};
    use crate::eval::judge::Part;
    use crate::eval::longmemeval::{Sampled, Selection};
    use crate::eval::{locomo, longmemeval};
    use crate::ml::device::Device;
    use crate::ml::embed::{HashEmbedder, MODEL_DIM, MODEL_NAME};
    use crate::read::bench::config_at;

    /// Runs of a pair before the test gives up on a busy machine
    const ATTEMPTS: usize = 5;

    const LOCOMO: &str = r#"[{
        "sample_id": "conv-1",
        "conversation": {
            "speaker_a": "Caroline",
            "speaker_b": "Melanie",
            "session_1_date_time": "1:56 pm on 8 May, 2023",
            "session_1": [
                {"speaker": "Caroline", "dia_id": "D1:1", "text": "I went to a support group yesterday."},
                {"speaker": "Melanie", "dia_id": "D1:2", "text": "That sounds like a good evening."}
            ],
            "session_2_date_time": "12:05 am on 9 May, 2023",
            "session_2": [
                {"speaker": "Melanie", "dia_id": "D2:1", "text": "I ran a charity race.", "blip_caption": "a runner at a finish line"},
                {"speaker": "Caroline", "dia_id": "D2:2", "text": "For mental health?"}
            ]
        },
        "qa": [
            {"question": "When did Caroline go to the support group?", "answer": "7 May 2023", "evidence": ["D1:1"], "category": 2},
            {"question": "Who ran a charity race?", "answer": "Melanie", "evidence": ["D2:1"], "category": 1}
        ]
    }]"#;

    const KINDS: [&str; 3] = ["single-session-user", "multi-session", "knowledge-update"];
    const THINGS: [&str; 9] = [
        "marathon",
        "sourdough",
        "telescope",
        "violin",
        "orchid",
        "kayak",
        "chessboard",
        "pottery",
        "lighthouse",
    ];

    /// Nine questions, three of each of three types, each with an answer session and a filler
    /// one, and an abstention question
    fn longmemeval_fixture() -> String {
        let mut questions: Vec<Value> = THINGS
            .iter()
            .enumerate()
            .map(|(at, thing)| {
                json!({
                    "question_id": format!("q{at}"),
                    "question_type": KINDS[at % KINDS.len()],
                    "question": format!("What did I buy for the {thing}?"),
                    "answer": format!("A case for the {thing}"),
                    "question_date": "2023/06/30 (Fri) 10:00",
                    "haystack_session_ids": [format!("answer_{at}"), format!("filler_{at}")],
                    "haystack_dates": ["2023/05/20 (Sat) 02:21", "2023/05/22 (Mon) 14:05"],
                    "haystack_sessions": [
                        [
                            {"role": "user", "content": format!("I bought a case for the {thing} last week."), "has_answer": true},
                            {"role": "assistant", "content": "That will keep it safe."}
                        ],
                        [
                            {"role": "user", "content": "How do I bake bread?"},
                            {"role": "assistant", "content": "Mix flour, water and yeast."}
                        ]
                    ],
                    "answer_session_ids": [format!("answer_{at}")]
                })
            })
            .collect();
        questions.push(json!({
            "question_id": "q9_abs",
            "question_type": "temporal-reasoning",
            "question": "When did I visit Mars?",
            "answer": "You never mentioned Mars.",
            "question_date": "2023/07/01 (Sat) 10:00",
            "haystack_session_ids": ["mars"],
            "haystack_dates": ["2023/07/01 (Sat) 09:00"],
            "haystack_sessions": [[{"role": "user", "content": "Tell me about rockets."}]],
            "answer_session_ids": ["mars"]
        }));
        Value::Array(questions).to_string()
    }

    fn questions() -> Vec<longmemeval::Question> {
        longmemeval::parse(longmemeval_fixture().as_bytes()).unwrap()
    }

    fn writer(config: &Config) -> Result<Writer> {
        let embedder = HashEmbedder::new(MODEL_NAME, MODEL_DIM, Device::Cpu);
        Writer::spawn_configured(config, Some(Box::new(embedder)), None, None)
    }

    fn source(options: &Options) -> Source<'_> {
        Source {
            options,
            writer: &writer,
            vectors_within: Duration::from_secs(60),
        }
    }

    fn kept_in(dir: &Path) -> Options {
        Options {
            dir: Some(dir.to_path_buf()),
            rebuild: Rebuild::Stale,
        }
    }

    fn run_longmemeval(
        options: &Options,
        dataset: &str,
        selection: Selection,
        log: &mut Log,
    ) -> longmemeval::Report {
        longmemeval::run_on(questions(), dataset, selection, &source(options), log).unwrap()
    }

    /// Opens the index of the whole longmemeval fixture and closes it, with no search
    fn open_longmemeval(options: &Options) -> Used {
        let questions = questions();
        let ids: Vec<&str> = questions
            .iter()
            .filter(|question| !question.abstention())
            .map(|question| question.id.as_str())
            .collect();
        let key = Key::new(
            "longmemeval",
            "fixture",
            selection("all", &ids),
            LONGMEMEVAL_DOCUMENTS,
        );
        open(&source(options), key, &|config| {
            longmemeval::write_archives(config, &questions)
        })
        .unwrap()
        .used
    }

    /// The entries of a folder's `.trash`, one per rebuild
    fn moved_aside(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir.join(TRASH)).map_or_else(
            |_| Vec::new(),
            |entries| entries.map(|entry| entry.unwrap().path()).collect(),
        )
    }

    /// A report without what the clock decides: the times, and each served score, which moves
    /// with the clock through recency. `state` and `ingest_secs` say built or reused
    fn timeless(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for key in ["ran_at", "ms", "p50_ms", "p95_ms", "state", "ingest_secs"] {
                    map.remove(key);
                }
                if let Some(Value::String(served)) = map.get("served") {
                    let mut hit: Value = serde_json::from_str(served).unwrap();
                    hit.as_object_mut().unwrap().remove("score");
                    map.insert("served".to_string(), hit);
                }
                map.values_mut().for_each(timeless);
            }
            Value::Array(items) => items.iter_mut().for_each(timeless),
            _ => {}
        }
    }

    struct Pair {
        built: Value,
        reused: Value,
        /// The header of each run's debug log
        headers: Vec<Value>,
    }

    /**
     * Runs `run` twice on one kept folder and returns both reports. A search whose query vector
     * misses its 120 ms wait ranks on keywords alone, which a busy machine causes at random, so
     * a pair that holds such a search is run again in a new folder
     **/
    fn built_then_reused(run: &dyn Fn(&Options, &mut Log) -> Value) -> Pair {
        for _ in 0..ATTEMPTS {
            let root = tempfile::tempdir().unwrap();
            let options = kept_in(&root.path().join("index"));
            let mut reports = Vec::new();
            let mut headers = Vec::new();
            let mut keyword_only = 0;
            for name in ["built", "reused"] {
                let paths = Paths {
                    debug: Some(root.path().join(format!("{name}.jsonl"))),
                    trace: None,
                };
                let mut log = Log::open(&paths, Start::default()).unwrap();
                reports.push(run(&options, &mut log));
                let (path, footer) = log.finish().unwrap().expect("the run has a debug log");
                keyword_only += footer.keyword_only;
                let text = fs::read_to_string(path).unwrap();
                headers.push(serde_json::from_str(text.lines().next().unwrap()).unwrap());
            }
            assert!(
                moved_aside(&root.path().join("index")).is_empty(),
                "a matching key moved the index aside"
            );
            if keyword_only == 0 {
                let reused = reports.pop().unwrap();
                let built = reports.pop().unwrap();
                return Pair {
                    built,
                    reused,
                    headers,
                };
            }
        }
        panic!("every one of {ATTEMPTS} pairs had a search without its query vector");
    }

    fn assert_same_apart_from_timings(mut pair: Pair) {
        for (report, header, state, secs) in [
            (&pair.built, &pair.headers[0], "built", true),
            (&pair.reused, &pair.headers[1], "reused", false),
        ] {
            assert_eq!(report["index"]["state"], state);
            assert_eq!(header["index"]["state"], state);
            assert_eq!(header["index"]["key"], report["index"]["key"]);
            assert_eq!(
                report["index"]["ingest_secs"].as_f64().unwrap() > 0.0,
                secs,
                "{}",
                report["index"]
            );
            assert_eq!(report["index"]["key"]["model"], MODEL_NAME);
            assert!(
                report["index"]["vectors"].as_i64().unwrap() > 0,
                "{}",
                report["index"]
            );
        }
        assert!(
            !pair.built["answers"].as_array().unwrap().is_empty(),
            "the fixture ran no question"
        );
        timeless(&mut pair.built);
        timeless(&mut pair.reused);
        assert_eq!(pair.built, pair.reused);
    }

    #[test]
    fn a_longmemeval_run_on_a_reused_index_gives_the_report_of_the_run_that_built_it() {
        assert_same_apart_from_timings(built_then_reused(&|options, log| {
            let report = run_longmemeval(options, "fixture", Selection::All, log);
            assert_eq!(report.answers.len(), 9);
            assert!(
                report.answers.iter().all(|answer| answer
                    .found
                    .first()
                    .is_some_and(|found| found.as_ref() == answer.evidence.first())),
                "a question did not find its answer session first"
            );
            // The served columns hold real values, so the comparison covers them
            let all = report.scores.last().expect("the report has a score");
            assert!(
                all.served_any_10 > 0.0 && all.unmarked == 0,
                "{:?}",
                report.scores
            );
            serde_json::to_value(&report).unwrap()
        }));
    }

    #[test]
    fn a_locomo_run_on_a_reused_index_gives_the_report_of_the_run_that_built_it() {
        let conversations = locomo::parse(LOCOMO.as_bytes()).unwrap();
        assert_same_apart_from_timings(built_then_reused(&|options, log| {
            let report = locomo::run_on(
                &conversations,
                "fixture",
                None,
                Part::All,
                &source(options),
                log,
            )
            .unwrap();
            assert_eq!(report.answers.len(), 2);
            let all = report.scores.last().expect("the report has a score");
            assert!(all.served_recall_10 > 0.0, "{:?}", report.scores);
            serde_json::to_value(&report).unwrap()
        }));
    }

    #[test]
    fn a_key_that_differs_rebuilds_and_names_the_part_that_changed() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("index");
        let key = open_longmemeval(&kept_in(&dir)).key;
        assert!(matches!(
            plan(&dir, &key, Rebuild::Stale).unwrap(),
            Plan::Reuse(_)
        ));
        let why = |change: &dyn Fn(&mut Key)| {
            let mut changed = key.clone();
            change(&mut changed);
            match plan(&dir, &changed, Rebuild::Stale).unwrap() {
                Plan::Rebuild(why) => why,
                Plan::Build | Plan::Reuse(_) => panic!("a changed key did not rebuild"),
            }
        };
        assert_eq!(
            why(&|key| key.dataset = "another file".to_string()),
            "the dataset changed"
        );
        assert_eq!(
            why(&|key| key.set = "locomo".to_string()),
            "the dataset changed"
        );
        assert_eq!(
            why(&|key| key.selection = "limit 5".to_string()),
            "the selection changed"
        );
        assert_eq!(
            why(&|key| key.model = "another-model".to_string()),
            "the model changed"
        );
        assert_eq!(why(&|key| key.dim = 1024), "the model changed");
        assert_eq!(
            why(&|key| key.chunker = "350 tokens, 50 overlap".to_string()),
            "the chunker changed"
        );
        assert_eq!(why(&|key| key.schema += 1), "the schema changed");
        assert_eq!(why(&|key| key.documents += 1), "the document form changed");
        assert_eq!(
            why(&|key| {
                key.model = "another-model".to_string();
                key.documents += 1;
            }),
            "the model and the document form changed"
        );
        assert!(matches!(
            plan(&dir, &key, Rebuild::Always).unwrap(),
            Plan::Rebuild(why) if why.contains("--index-rebuild")
        ));
        assert!(moved_aside(&dir).is_empty(), "a plan moved the index");
    }

    #[test]
    fn another_dataset_or_selection_builds_again_and_keeps_the_old_index_in_the_trash() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("index");
        let options = kept_in(&dir);
        let run = |dataset: &str, selection: Selection| {
            let report = run_longmemeval(&options, dataset, selection, &mut Log::off());
            let table = longmemeval::table(&report);
            (report.index.unwrap(), report.sample, table)
        };
        let (first, sample, table) = run("fixture", Selection::Sample(1));
        assert_eq!((first.state, first.rebuilt), (State::Built, None));
        // Three questions with two sessions each, and no session of a question outside the sample
        assert_eq!(first.docs, 6);
        assert_eq!(
            sample,
            Some(Sampled {
                per_type: 1,
                questions: 3
            })
        );
        assert!(
            table.starts_with(
                "sample: 1 per type, 3 questions. A sampled run is not a number to report\n"
            ),
            "{table}"
        );

        let (second, sample, table) = run("fixture", Selection::Sample(2));
        assert_eq!(second.state, State::Built);
        assert_eq!(second.rebuilt.as_deref(), Some("the selection changed"));
        assert_eq!(second.docs, 12);
        assert_eq!(sample.map(|sample| sample.questions), Some(6));
        assert!(
            table.starts_with("sample: 2 per type, 6 questions."),
            "{table}"
        );
        let aside = moved_aside(&dir);
        assert_eq!(aside.len(), 1, "{aside:?}");
        assert!(aside[0].join(KEY_FILE).exists() && aside[0].join("data/index.db").exists());

        let (third, _, _) = run("another file", Selection::Sample(2));
        assert_eq!(third.rebuilt.as_deref(), Some("the dataset changed"));
        assert_eq!(moved_aside(&dir).len(), 2);

        let (fourth, sample, table) = run("another file", Selection::Sample(2));
        assert_eq!((fourth.state, fourth.rebuilt), (State::Reused, None));
        assert_eq!(moved_aside(&dir).len(), 2);
        assert_eq!(sample.map(|sample| sample.questions), Some(6));
        assert!(table.starts_with("sample: 2 per type"), "{table}");
    }

    #[test]
    fn a_key_of_another_model_builds_again() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("index");
        let options = kept_in(&dir);
        open_longmemeval(&options);
        // The folder as a binary with another embedding model left it
        let path = dir.join(KEY_FILE);
        let mut kept: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        kept["key"]["model"] = json!("an-older-model");
        fs::write(&path, kept.to_string()).unwrap();
        let used = open_longmemeval(&options);
        assert_eq!(used.state, State::Built);
        assert_eq!(used.rebuilt.as_deref(), Some("the model changed"));
        assert_eq!(used.key.model, MODEL_NAME);
        assert_eq!(open_longmemeval(&options).state, State::Reused);
    }

    #[test]
    fn a_folder_with_a_key_and_too_few_vectors_builds_again() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("index");
        let options = kept_in(&dir);
        let built = open_longmemeval(&options);
        assert!(built.vectors >= built.docs, "{built:?}");
        let conn = Connection::open(index_db(&dir)).unwrap();
        conn.execute(
            "DELETE FROM vectors WHERE chunk_id = (SELECT min(chunk_id) FROM vectors)",
            [],
        )
        .unwrap();
        drop(conn);
        let used = open_longmemeval(&options);
        assert_eq!(used.state, State::Built);
        let why = used.rebuilt.expect("the folder was built again");
        assert!(
            why.contains(&format!("{} vectors of {MODEL_NAME}", built.vectors - 1)),
            "{why}"
        );
        assert_eq!(used.vectors, built.vectors);
        assert_eq!(moved_aside(&dir).len(), 1);
    }

    #[test]
    fn vectors_of_a_model_that_is_not_the_current_one_do_not_count() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("index");
        let options = kept_in(&dir);
        let built = open_longmemeval(&options);
        let conn = Connection::open(index_db(&dir)).unwrap();
        conn.execute("UPDATE vectors SET model = 'an-older-model'", [])
            .unwrap();
        drop(conn);
        assert_eq!(counts(&index_db(&dir), &built.key).unwrap().vectors, 0);
        assert!(matches!(
            plan(&dir, &built.key, Rebuild::Stale).unwrap(),
            Plan::Rebuild(why) if why.contains("0 vectors")
        ));
    }

    #[test]
    fn a_build_that_was_killed_before_its_key_builds_again() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("index");
        let options = kept_in(&dir);
        open_longmemeval(&options);
        // The key is written last, so a killed build leaves the documents and the index without it
        fs::remove_file(dir.join(KEY_FILE)).unwrap();
        let used = open_longmemeval(&options);
        assert_eq!(used.state, State::Built);
        assert_eq!(
            used.rebuilt.as_deref(),
            Some("it has no key, so its last build did not finish")
        );
        assert!(dir.join(KEY_FILE).exists());
        assert_eq!(moved_aside(&dir).len(), 1);
        assert_eq!(open_longmemeval(&options).state, State::Reused);
    }

    #[test]
    fn index_rebuild_builds_again_and_no_folder_keeps_nothing() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("index");
        open_longmemeval(&kept_in(&dir));
        let forced = Options {
            dir: Some(dir.clone()),
            rebuild: Rebuild::Always,
        };
        let used = open_longmemeval(&forced);
        assert_eq!(used.state, State::Built);
        assert!(
            used.rebuilt
                .is_some_and(|why| why.contains("--index-rebuild"))
        );
        assert_eq!(moved_aside(&dir).len(), 1);

        let temporary = open_longmemeval(&Options::default());
        assert_eq!((temporary.state, temporary.dir), (State::Built, None));
    }

    #[test]
    fn a_sample_takes_the_same_questions_of_each_type_and_a_larger_one_holds_a_smaller() {
        let ids = |per_type: usize| -> Vec<String> {
            longmemeval::sample(questions(), per_type)
                .into_iter()
                .filter(|question| !question.abstention())
                .map(|question| question.id)
                .collect()
        };
        let two = ids(2);
        assert_eq!(two.len(), 6, "{two:?}");
        for kind in KINDS {
            let of_kind = longmemeval::sample(questions(), 2)
                .iter()
                .filter(|question| question.kind == kind)
                .count();
            assert_eq!(of_kind, 2, "{kind}");
        }
        assert_eq!(two, ids(2), "the sample moved between runs");
        // Reversed input, as another file order would give
        let mut reversed = questions();
        reversed.reverse();
        let mut from_reversed: Vec<String> = longmemeval::sample(reversed, 2)
            .into_iter()
            .filter(|question| !question.abstention())
            .map(|question| question.id)
            .collect();
        from_reversed.reverse();
        assert_eq!(two, from_reversed);

        let one = ids(1);
        let three = ids(3);
        assert_eq!((one.len(), three.len()), (3, 9));
        assert!(one.iter().all(|id| two.contains(id)), "{one:?} {two:?}");
        assert!(two.iter().all(|id| three.contains(id)), "{two:?} {three:?}");
        assert_eq!(ids(50).len(), 9, "a type with fewer gives all it has");
        assert_eq!(
            longmemeval::sample(questions(), 2)
                .iter()
                .filter(|question| question.abstention())
                .count(),
            1,
            "an abstention question is still counted"
        );
    }

    #[test]
    fn sample_with_limit_is_an_error() {
        let err = Selection::new(Some(5), Some(2)).expect_err("--limit with --sample is refused");
        assert!(err.to_string().contains("--sample"), "{err}");
        assert_eq!(Selection::new(Some(5), None).unwrap(), Selection::Limit(5));
        assert_eq!(Selection::new(None, Some(2)).unwrap(), Selection::Sample(2));
        assert_eq!(Selection::new(None, None).unwrap(), Selection::All);
    }

    fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files_under(&path, out);
            } else {
                out.push(path);
            }
        }
    }

    /// The sha256 of every file under `root`, by its path from there and its text, in path order
    fn tree_hash(root: &Path) -> String {
        let mut paths = Vec::new();
        files_under(root, &mut paths);
        paths.sort();
        let mut digest = Sha256::new();
        for path in paths {
            let name = path.strip_prefix(root).unwrap().to_string_lossy();
            digest.update(name.as_bytes());
            digest.update([0]);
            digest.update(fs::read(&path).unwrap());
            digest.update([0]);
        }
        format!("{:x}", digest.finalize())
    }

    /**
     * A kept index holds the documents an earlier build wrote. When this fails, the code that
     * writes them changed: bump `LOCOMO_DOCUMENTS` or `LONGMEMEVAL_DOCUMENTS`, so every kept index
     * is built again, and put the new hash here
     **/
    #[test]
    fn the_documents_of_each_fixture_change_only_with_their_version() {
        let root = tempfile::tempdir().unwrap();
        let config = config_at(&root.path().join("locomo"));
        let conversations = locomo::parse(LOCOMO.as_bytes()).unwrap();
        assert_eq!(locomo::write_archives(&config, &conversations).unwrap(), 2);
        let locomo_hash = tree_hash(&config.raw_dir());

        let config = config_at(&root.path().join("longmemeval"));
        assert_eq!(
            longmemeval::write_archives(&config, &questions()).unwrap(),
            18
        );
        let longmemeval_hash = tree_hash(&config.raw_dir());
        assert_eq!(
            [
                (LOCOMO_DOCUMENTS, locomo_hash.as_str()),
                (LONGMEMEVAL_DOCUMENTS, longmemeval_hash.as_str()),
            ],
            [
                (
                    1,
                    "7a32b25e2ccc35a9d9e5b7d98b7f222621675698af3cdeaea430cbdadd90d762"
                ),
                (
                    1,
                    "1d04295124c23ac25bc0a48747e48538689fc88a35146581f86e93a44c991f9a"
                ),
            ]
        );
    }
}
