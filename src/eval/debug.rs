//! The debug log every eval run writes: a header, one line per question with where each gold item
//! ranked in every list, and a footer. `--trace` writes the same lines with the whole search trace

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File};
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::clock;
use crate::config::Config;
use crate::eval::EVAL_VECTOR_WAIT;
use crate::eval::codemap::run_for;
use crate::eval::index::Used;
use crate::eval::preflight::{Load, Seen};
use crate::eval::sessions::Question;
use crate::ml::embed;
use crate::read::search::trace::{RAN, Record, TOP};
use crate::store::db::Writer;
use crate::store::filters::{Ask, Asker, QUERY_VECTOR_WAIT};

/// Rows of each list an eval asks the trace for, so a gold item is found down to this rank.
/// `--depth` asks for more
pub const DEPTH: usize = 50;
/// The rank a gold item must reach to count as found
pub const FOUND: usize = 10;

/// Where a run writes its logs. `None` writes none
#[derive(Debug, Default, Clone)]
pub struct Paths {
    /// One short line per question, on by default
    pub debug: Option<PathBuf>,
    /// The same lines with the whole trace, for `--trace`
    pub trace: Option<PathBuf>,
}

/// The debug log of a run with `--out`, else one under the state folder, else none
pub fn debug_path(out: Option<&Path>, state: Option<&Path>, set: &str) -> Option<PathBuf> {
    match (out, state) {
        (Some(out), _) => Some(out.with_extension("debug.jsonl")),
        (None, Some(state)) => {
            let day: String = clock::now_utc().chars().take(10).collect();
            Some(
                state
                    .join("eval")
                    .join("logs")
                    .join(format!("{day}-{set}.jsonl")),
            )
        }
        (None, None) => None,
    }
}

/// The commit the binary was run from: `BRAIN_COMMIT`, else the work tree it runs in
pub fn commit() -> String {
    if let Ok(commit) = env::var("BRAIN_COMMIT")
        && !commit.is_empty()
    {
        return commit;
    }
    let mut git = Command::new("git");
    git.args(["rev-parse", "--short", "HEAD"]);
    match run_for(git, Duration::from_secs(2)) {
        Ok(ran) if ran.status.is_some_and(|status| status.success()) => {
            ran.stdout.trim().to_string()
        }
        _ => "unknown".to_string(),
    }
}

/// What ran and how, so two logs can be told apart before their numbers are compared
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Header {
    pub kind: String,
    pub set: String,
    pub ran_at: String,
    pub commit: String,
    pub version: String,
    pub embed_model: String,
    pub rerank_model: String,
    /// `cuda` or `cpu (<reason>)`, absent with no embedder
    #[serde(default)]
    pub embed_device: Option<String>,
    #[serde(default)]
    pub rerank_device: Option<String>,
    /// The config that changes what a search returns or how long it may take
    pub search: BTreeMap<String, u64>,
    /// What the preflight saw before the run
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<Seen>,
    /// Whether the run built its index or reused a kept one. A reused run's wall time holds no ingest
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<Used>,
}

impl Header {
    pub fn new(set: &str, config: &Config, writer: &Writer) -> Self {
        let devices = writer.devices();
        let millis = |took: Duration| u64::try_from(took.as_millis()).unwrap_or(u64::MAX);
        Self {
            kind: "header".to_string(),
            set: set.to_string(),
            ran_at: clock::now_utc(),
            commit: commit(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            embed_model: embed::MODEL_NAME.to_string(),
            rerank_model: config.search.reranker().spec(),
            embed_device: devices.embed,
            rerank_device: devices.rerank.map(str::to_string),
            search: BTreeMap::from([
                ("slow_ms".to_string(), config.search.slow_ms),
                (
                    "query_vector_wait_ms".to_string(),
                    millis(QUERY_VECTOR_WAIT),
                ),
                (
                    "trace_rows".to_string(),
                    u64::try_from(DEPTH).unwrap_or(u64::MAX),
                ),
                (
                    "embed_batch".to_string(),
                    u64::try_from(config.gpu.embed_batch).unwrap_or(u64::MAX),
                ),
                ("vram_mb".to_string(), config.gpu.vram_mb),
            ]),
            load: None,
            index: None,
        }
    }
}

/// A gold item of a question: an evidence turn or an answer session
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Gold {
    pub id: String,
    /// Its rank among the hits, `None` when no hit shows it
    pub rank: Option<usize>,
    /// The rank of its session in each list, `None` when the list's first `trace_rows` rows lack it
    pub lists: BTreeMap<String, Option<usize>>,
}

impl Gold {
    pub fn found(&self) -> bool {
        self.rank.is_some_and(|rank| rank <= FOUND)
    }
}

/// A gold item as an eval knows it: its rank among the hits and the path ends of its session
pub struct Wanted {
    pub id: String,
    pub rank: Option<usize>,
    pub paths: Vec<String>,
}

/// One question of a run
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionLine {
    pub kind: String,
    pub conversation: String,
    pub question: String,
    pub category: String,
    pub gold: Vec<Gold>,
    /// `ran`, or why the search went without the vector lists
    pub vectors: String,
    pub reranked: bool,
    /// Rows each list returned
    pub rows: BTreeMap<String, usize>,
    pub ms: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace: Option<Record>,
}

impl QuestionLine {
    pub fn new(
        conversation: &str,
        question: &str,
        category: &str,
        wanted: &[Wanted],
        record: Record,
    ) -> Self {
        let gold = wanted
            .iter()
            .map(|item| Gold {
                id: item.id.clone(),
                rank: item.rank,
                lists: record
                    .lists
                    .iter()
                    .map(|list| {
                        let rank = record.rank_in(&list.name, |path| {
                            item.paths.iter().any(|end| path.ends_with(end.as_str()))
                        });
                        (list.name.clone(), rank)
                    })
                    .collect(),
            })
            .collect();
        Self {
            kind: "question".to_string(),
            conversation: conversation.to_string(),
            question: question.to_string(),
            category: category.to_string(),
            gold,
            vectors: record.vectors.clone(),
            reranked: record.rerank.ran,
            rows: record
                .lists
                .iter()
                .map(|list| (list.name.clone(), list.rows))
                .collect(),
            ms: record.ms.clone(),
            trace: Some(record),
        }
    }

    /// A real-session question, whose one gold item is its source session at `rank` among the hits
    pub fn session(question: &Question, rank: Option<usize>, record: Record) -> Self {
        let source = Wanted {
            id: "source".to_string(),
            rank,
            paths: vec![question.path.clone()],
        };
        Self::new(
            &question.path,
            &question.question,
            "sessions",
            &[source],
            record,
        )
    }

    /// False when a gold item is not among the first `FOUND` hits
    pub fn found(&self) -> bool {
        self.gold.iter().all(Gold::found)
    }

    /// The gold items not among the first `FOUND` hits
    pub fn lost_gold(&self) -> impl Iterator<Item = &Gold> {
        self.gold.iter().filter(|gold| !gold.found())
    }

    /// The gold item `id`
    pub fn gold(&self, id: &str) -> Option<&Gold> {
        self.gold.iter().find(|item| item.id == id)
    }

    /// The best rank of the question's lost gold items in `list`
    pub fn best_rank(&self, list: &str) -> Option<usize> {
        self.lost_gold()
            .filter_map(|gold| gold.lists.get(list).copied().flatten())
            .min()
    }

    /// The names of the lists the search ran
    pub fn lists(&self) -> impl Iterator<Item = &String> {
        self.rows.keys()
    }

    /// True when the search took `slow_ms` or longer
    fn is_slow(&self, slow_ms: u64) -> bool {
        self.ms.get("total").copied().unwrap_or(0) >= slow_ms
    }

    /// Writes the line with its trace cut to `TOP` rows to `trace`, then without it to `debug`
    fn write(
        mut self,
        trace: Option<&mut BufWriter<File>>,
        debug: Option<&mut BufWriter<File>>,
    ) -> Result<()> {
        if let Some(file) = trace {
            if let Some(record) = &mut self.trace {
                record.cut(TOP);
            }
            write_line(file, &self)?;
        }
        self.trace = None;
        if let Some(file) = debug {
            write_line(file, &self)?;
        }
        Ok(())
    }
}

/// The totals of a run. `keyword_only` counts the searches that ranked without the vector lists
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Footer {
    pub kind: String,
    pub questions: usize,
    pub lost: usize,
    pub keyword_only: usize,
    /// Why, by the reason the search gave
    pub keyword_only_why: BTreeMap<String, usize>,
    pub not_reranked: usize,
    /// Searches whose stages took longer than `[search] slow_ms`
    pub slow: usize,
    /// The machine's load before and after the run, and whether the run counts as loaded
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<Seen>,
}

impl Footer {
    /// One line for the end of a run
    pub fn summary(&self) -> String {
        format!(
            "{} questions, {} lost, {} keyword-only, {} not reranked, {} slow",
            self.questions, self.lost, self.keyword_only, self.not_reranked, self.slow
        )
    }
}

/// What a run's log knows before the run, besides its files
#[derive(Default)]
pub struct Start {
    /// What the preflight saw
    pub seen: Option<Seen>,
    /// How to read the load again when the run ends
    pub read: Option<Box<dyn Fn() -> Load>>,
    /// `--live-wait` sets the served path's 120 ms, to measure that path under load
    pub vector_wait: Option<Duration>,
    /// `--depth`: the rows of each list the trace keeps and the least each list fetches
    pub depth: Option<usize>,
}

/// The open log files of a run
#[derive(Default)]
pub struct Log {
    debug: Option<(PathBuf, BufWriter<File>)>,
    trace: Option<BufWriter<File>>,
    slow_ms: u64,
    footer: Footer,
    seen: Option<Seen>,
    read: Option<Box<dyn Fn() -> Load>>,
    /// How long each question's search waits for its query vector, the eval's long wait unless set
    vector_wait: Option<Duration>,
    depth: Option<usize>,
}

pub(super) fn create(path: &Path) -> Result<BufWriter<File>> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let file = File::create(path).with_context(|| format!("create {}", path.display()))?;
    Ok(BufWriter::new(file))
}

pub(super) fn write_line(file: &mut BufWriter<File>, line: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *file, line).context("write a debug log line")?;
    file.write_all(b"\n").context("write a debug log line")
}

impl Log {
    /// A log that writes nothing, and asks the search for no trace
    pub fn off() -> Self {
        Self::default()
    }

    pub fn open(paths: &Paths, start: Start) -> Result<Self> {
        Ok(Self {
            debug: paths
                .debug
                .as_ref()
                .map(|path| Ok::<_, anyhow::Error>((path.clone(), create(path)?)))
                .transpose()?,
            trace: paths.trace.as_deref().map(create).transpose()?,
            seen: start.seen,
            read: start.read,
            vector_wait: start.vector_wait,
            depth: start.depth,
            ..Self::default()
        })
    }

    /// What a question's search asks of its trace
    pub fn ask(&self) -> Ask {
        let on = self.debug.is_some() || self.trace.is_some();
        Ask {
            rows: on.then(|| self.depth()),
            lists: self.depth.filter(|_| on),
            caller: Asker::Cli,
        }
    }

    /// The rows of each list the trace keeps
    pub fn depth(&self) -> usize {
        self.depth.unwrap_or(DEPTH)
    }

    /// How long a question's search waits for its query vector
    pub fn vector_wait(&self) -> Duration {
        self.vector_wait.unwrap_or(EVAL_VECTOR_WAIT)
    }

    /// Reads the load after the run. Returns what the preflight saw with it, for the report
    pub fn load_after(&mut self) -> Option<Seen> {
        if let (Some(seen), Some(read)) = (&mut self.seen, &self.read) {
            seen.finish(read());
        }
        self.seen.clone()
    }

    /// What the preflight saw, and after `load_after` the load at the end, as one line
    pub fn load_summary(&self) -> Option<String> {
        self.seen.as_ref().map(Seen::summary)
    }

    /// Writes the header with what the preflight saw and `used`, the index the run searches
    pub fn header(&mut self, header: &Header, used: Option<&Used>) -> Result<()> {
        self.slow_ms = header.search.get("slow_ms").copied().unwrap_or(u64::MAX);
        self.footer.kind = "footer".to_string();
        let mut header = Header {
            load: self.seen.clone(),
            index: used.cloned(),
            ..header.clone()
        };
        let wait = u64::try_from(self.vector_wait().as_millis()).unwrap_or(u64::MAX);
        header
            .search
            .insert("query_vector_wait_ms".to_string(), wait);
        let depth = u64::try_from(self.depth()).unwrap_or(u64::MAX);
        header.search.insert("trace_rows".to_string(), depth);
        if let Some((_, file)) = &mut self.debug {
            write_line(file, &header)?;
        }
        Ok(())
    }

    /// Writes one question: short to the debug log, with its trace to the trace file
    pub fn question(&mut self, line: QuestionLine) -> Result<()> {
        let footer = &mut self.footer;
        footer.questions += 1;
        if !line.found() {
            footer.lost += 1;
        }
        if line.vectors != RAN {
            footer.keyword_only += 1;
            *footer
                .keyword_only_why
                .entry(line.vectors.clone())
                .or_default() += 1;
        }
        if !line.reranked {
            footer.not_reranked += 1;
        }
        if line.is_slow(self.slow_ms) {
            footer.slow += 1;
        }
        line.write(
            self.trace.as_mut(),
            self.debug.as_mut().map(|(_, file)| file),
        )
    }

    /// Writes the footer and returns the debug log's path with the totals
    pub fn finish(mut self) -> Result<Option<(PathBuf, Footer)>> {
        self.footer.load = self.seen.take();
        if let Some(mut file) = self.trace {
            file.flush().context("write the trace file")?;
        }
        let Some((path, mut file)) = self.debug else {
            return Ok(None);
        };
        write_line(&mut file, &self.footer)?;
        file.flush().context("write the debug log")?;
        Ok(Some((path, self.footer)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_debug_log_sits_beside_the_report_or_in_the_state_folder() {
        assert_eq!(
            debug_path(Some(Path::new("/runs/locomo.json")), None, "locomo"),
            Some(PathBuf::from("/runs/locomo.debug.jsonl"))
        );
        let in_state = debug_path(None, Some(Path::new("/state")), "locomo").unwrap();
        let name = in_state.file_name().unwrap().to_string_lossy().to_string();
        assert!(in_state.starts_with("/state/eval/logs"), "{in_state:?}");
        assert!(
            name.ends_with("-locomo.jsonl") && name.len() == 23,
            "{name}"
        );
        assert_eq!(debug_path(None, None, "locomo"), None);
    }
}
