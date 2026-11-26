//! One line per eval run in `data_dir/eval-history.jsonl`, so the trend of every set is kept in
//! brain's data folder while the private sets stay out of the repo

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::clock;
use crate::eval::judge::Part;
use crate::eval::preflight::Seen;
use crate::eval::protocol::{LOCOMO_SHA256, LONGMEMEVAL_SHA256};
use crate::eval::{debug, locomo, longmemeval};

const FILE: &str = "eval-history.jsonl";
/// Hex digits of a set's sha256 kept in a line, enough to tell two sets apart
const HASH_DIGITS: usize = 12;

/// One run of one set: when, from which build, on which set, and its numbers
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub at: String,
    pub commit: String,
    pub version: String,
    pub set: String,
    /// The sha256 of the set's file, cut to 12 digits, so a changed set reads as a new set
    pub hash: String,
    /// The sha256 of the relevance judgement the numbers were scored against, when there is one
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    /// The machine was busy, so the numbers are not ones to report
    #[serde(default)]
    pub loaded: bool,
    /// Each number by name, in the order the set prints them
    pub numbers: Map<String, Value>,
}

impl Entry {
    /// An entry of this build and this moment
    pub fn new(set: &str, hash: &str, load: Option<&Seen>, numbers: &[(&str, f64)]) -> Self {
        Self {
            at: clock::now_utc(),
            commit: debug::commit(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            set: set.to_string(),
            hash: hash.chars().take(HASH_DIGITS).collect(),
            pool: None,
            loaded: load.is_some_and(|load| load.loaded),
            numbers: numbers
                .iter()
                .map(|(name, value)| ((*name).to_string(), Value::from(*value)))
                .collect(),
        }
    }
}

pub fn path(data_dir: &Path) -> PathBuf {
    data_dir.join(FILE)
}

/// The sha256 of a set's bytes, as the history records it
pub fn digest(bytes: &[u8]) -> String {
    let hex = format!("{:x}", Sha256::digest(bytes));
    hex.chars().take(HASH_DIGITS).collect()
}

/// Appends one line and syncs it. Returns the file's path
pub fn append(data_dir: &Path, entry: &Entry) -> Result<PathBuf> {
    fs::create_dir_all(data_dir).with_context(|| format!("create {}", data_dir.display()))?;
    let path = path(data_dir);
    let mut line = serde_json::to_string(entry).context("serialize the history line")?;
    line.push('\n');
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    file.write_all(line.as_bytes())
        .with_context(|| format!("write {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("sync {}", path.display()))?;
    Ok(path)
}

/// Every line, oldest first. A line that does not parse, such as one a crash cut short, is skipped
pub fn read(data_dir: &Path) -> Result<Vec<Entry>> {
    let path = path(data_dir);
    match fs::read_to_string(&path) {
        Ok(text) => Ok(text
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err).with_context(|| format!("read {}", path.display())),
    }
}

/// The history line of a `LoCoMo` run, from the scores over every question
pub fn locomo(report: &locomo::Report, part: Part) -> Option<Entry> {
    let all = report.scores.iter().find(|score| score.category == "all")?;
    let set = match part {
        Part::All => "locomo",
        Part::Open => "locomo open",
        Part::Sealed => "locomo sealed",
    };
    Some(Entry::new(
        set,
        LOCOMO_SHA256,
        report.load.as_ref(),
        &[
            ("turn@5", all.turn_recall_5),
            ("turn@10", all.turn_recall_10),
            ("served@10", all.served_recall_10),
            ("session@10", all.session_recall_10),
            ("MRR", all.mrr),
            ("p50_ms", all.p50_ms),
            ("p95_ms", all.p95_ms),
        ],
    ))
}

/// The history line of a `LongMemEval` run, from the scores over every question
pub fn longmemeval(report: &longmemeval::Report) -> Option<Entry> {
    let all = report.scores.iter().find(|score| score.kind == "all")?;
    Some(Entry::new(
        "longmemeval",
        LONGMEMEVAL_SHA256,
        report.load.as_ref(),
        &[
            ("recall@5", all.recall_5),
            ("recall@10", all.recall_10),
            ("hit@10", all.hit_10),
            ("MRR", all.mrr),
            ("p50_ms", all.p50_ms),
            ("p95_ms", all.p95_ms),
        ],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serve::ui::{self, Side};

    #[test]
    fn a_run_appends_one_line_with_its_build_its_set_and_its_numbers() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(dir.path()).unwrap(), Vec::<Entry>::new());
        let first = Entry::new(
            "sessions",
            &digest(b"invented set"),
            None,
            &[("strict@10", 0.5), ("p95_ms", 93.0)],
        );
        let file = append(dir.path(), &first).unwrap();
        let busy = Seen {
            loaded: true,
            ..Seen::default()
        };
        let mut second = Entry::new(
            "queries",
            "0123456789abcdef",
            Some(&busy),
            &[("brain MRR", 0.7)],
        );
        assert!(second.loaded);
        second.pool = Some(digest(b"invented pool"));
        append(dir.path(), &second).unwrap();

        let text = fs::read_to_string(&file).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        let line: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(line["set"], "sessions", "{line}");
        assert_eq!(line["hash"].as_str().unwrap().len(), HASH_DIGITS, "{line}");
        assert_eq!(line["numbers"]["strict@10"], 0.5, "{line}");
        assert_eq!(line["version"], env!("CARGO_PKG_VERSION"), "{line}");
        assert!(line["at"].as_str().unwrap().ends_with('Z'), "{line}");
        assert!(!line["commit"].as_str().unwrap().is_empty(), "{line}");
        let names: Vec<&String> = first.numbers.keys().collect();
        assert_eq!(
            names,
            ["strict@10", "p95_ms"],
            "the numbers keep their order"
        );

        assert_eq!(read(dir.path()).unwrap(), [first, second.clone()]);
        assert_eq!(second.hash, "0123456789ab");
        // A torn last line is skipped, the lines before it still read
        fs::write(&file, format!("{text}{{\"at\":")).unwrap();
        assert_eq!(read(dir.path()).unwrap().len(), 2);
    }

    #[test]
    fn the_eval_page_lists_every_set_with_its_latest_numbers_and_its_history() {
        let entry = |set: &str, at: &str, value: f64| Entry {
            at: at.to_string(),
            ..Entry::new(set, "abc", None, &[("recall@10", value), ("p50_ms", 84.0)])
        };
        let mut loaded = entry("queries", "2026-01-03T00:00:00Z", 0.625);
        loaded.loaded = true;
        let history = [
            entry("sessions", "2026-01-01T00:00:00Z", 0.411),
            entry("queries", "2026-01-02T00:00:00Z", 0.522),
            entry("sessions", "2026-01-04T00:00:00Z", 0.433),
            loaded,
        ];
        let html = ui::eval(None, &history, &Side::default()).0;
        assert!(!html.contains("No eval has been run yet"), "{html}");
        let sessions = html.find("<h2>sessions</h2>").expect("the sessions set");
        let queries = html.find("<h2>queries</h2>").expect("the queries set");
        assert!(
            sessions < queries,
            "sets in the order they first ran: {html}"
        );
        for value in ["0.411", "0.433", "0.522", "0.625", "84 ms"] {
            assert!(html.contains(value), "{value}: {html}");
        }
        // The latest run leads each set, then the history oldest first
        let latest = &html[sessions..queries];
        let head = latest.find("0.433").unwrap();
        let older = latest.find("0.411").unwrap();
        let newer = latest[older..].find("0.433").unwrap() + older;
        assert!(head < older && older < newer, "{latest}");
        assert!(html[queries..].contains("loaded"), "{html}");
        assert!(
            ui::eval(None, &[], &Side::default())
                .0
                .contains("No eval has been run yet"),
            "an empty history and no report"
        );
    }
}
