//! The `[[pairs]]` of a `brain eval --file` set: an old statement, the new one that replaced it and
//! a question only the new one answers. The run counts the questions whose first hit is the new one

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::clock;
use crate::config::{Config, SESSIONS};
use crate::eval::history::Entry;
use crate::eval::index::{temp_config, wait_for_vectors};
use crate::eval::sessions::share;
use crate::eval::{EVAL_VECTOR_WAIT, TOP_K, Thresholds, WARM};
use crate::read::search::search_with;
use crate::store::acl::Access;
use crate::store::db::Writer;
use crate::store::filters::Filters;
use crate::upkeep::ingest;

/// How long `run` waits for the vectors of the pairs, which are two short chunks each
const VECTORS_WITHIN: Duration = Duration::from_mins(10);
const DAY_SECS: u64 = 86_400;

/// Where the old statement lives. The new one is always a note
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Notes,
    Session,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pair {
    pub question: String,
    pub old: String,
    pub new: String,
    #[serde(default)]
    pub kind: Kind,
    /// How many days before the new statement the old one was written. The new one is dated today
    #[serde(default = "default_days")]
    pub days: u32,
    /// The old note has `status: superseded` and the new one names it, as after a `remember`
    /// that replaced it
    #[serde(default)]
    pub superseded: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KindScore {
    pub kind: Kind,
    pub pairs: usize,
    pub first: usize,
    pub share: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseReport {
    pub question: String,
    pub kind: Kind,
    /// The place of each statement in the top 10, from 1, absent when the search did not find it
    pub new_rank: Option<usize>,
    pub old_rank: Option<usize>,
    pub hits: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub pairs: usize,
    /// The questions whose first hit is the new statement
    pub first: usize,
    pub share: f64,
    pub kinds: Vec<KindScore>,
    pub cases: Vec<CaseReport>,
}

/// The paths of one pair's two statements in the index
struct Placed {
    old: String,
    new: String,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Notes => "notes",
            Self::Session => "session",
        }
    }
}

fn default_days() -> u32 {
    30
}

/// Loads the pairs into a fresh index in a temp folder, with both models as the server runs them,
/// and asks each question
pub fn run(pairs: &[Pair]) -> Result<Report> {
    let temp = tempfile::tempdir().context("create the eval folder")?;
    let config = temp_config(temp.path())?;
    let writer = Writer::open_embedding(&config)?;
    evaluate(&config, &writer, pairs, Some(VECTORS_WITHIN))
}

/// `run` on an empty index the caller made. `vectors_within` is `None` for a writer with no
/// embedder, which searches by keyword alone
pub fn evaluate(
    config: &Config,
    writer: &Writer,
    pairs: &[Pair],
    vectors_within: Option<Duration>,
) -> Result<Report> {
    let placed = write_pairs(config, pairs, clock::now_secs())?;
    ingest::ingest(config, writer)?;
    if let Some(within) = vectors_within {
        wait_for_vectors(config, within)?;
    }

    writer.warm_rerank(WARM);
    // Every status, so a superseded note competes for its place and the filter does not hide it
    let filters = Filters {
        status: Some("any".to_string()),
        limit: TOP_K,
        vector_wait: EVAL_VECTOR_WAIT,
        ..Filters::default()
    };
    let mut cases = Vec::new();
    for (pair, placed) in pairs.iter().zip(&placed) {
        let found = search_with(config, writer, &pair.question, &filters, &Access::all())?;
        let hits: Vec<String> = found.hits.into_iter().map(|hit| hit.path).collect();
        let rank = |path: &str| hits.iter().position(|hit| hit == path).map(|at| at + 1);
        cases.push(CaseReport {
            question: pair.question.clone(),
            kind: pair.kind,
            new_rank: rank(&placed.new),
            old_rank: rank(&placed.old),
            hits,
        });
    }

    Ok(report(cases))
}

fn report(cases: Vec<CaseReport>) -> Report {
    let count = |kind: Option<Kind>| {
        let of_kind = || {
            cases
                .iter()
                .filter(move |case| kind.is_none_or(|kind| case.kind == kind))
        };
        let first = of_kind().filter(|case| case.new_rank == Some(1)).count();
        (of_kind().count(), first)
    };
    let kinds = [Kind::Notes, Kind::Session]
        .into_iter()
        .map(|kind| (kind, count(Some(kind))))
        .filter(|(_, (pairs, _))| *pairs > 0)
        .map(|(kind, (pairs, first))| KindScore {
            kind,
            pairs,
            first,
            share: share(first, pairs),
        })
        .collect();
    let (pairs, first) = count(None);
    Report {
        pairs,
        first,
        share: share(first, pairs),
        kinds,
        cases,
    }
}

/// Writes each pair's two statements as files, the new one dated `now` and the old one `days`
/// before it. The names hold no word a question could match
fn write_pairs(config: &Config, pairs: &[Pair], now: u64) -> Result<Vec<Placed>> {
    let vault = config.vault.join("pairs");
    let today = clock::format_utc(now);
    let mut placed = Vec::new();
    for (n, pair) in pairs.iter().enumerate() {
        let at = n + 1;
        for (name, text) in [
            ("question", &pair.question),
            ("old", &pair.old),
            ("new", &pair.new),
        ] {
            if text.trim().is_empty() {
                bail!("pair {at} has an empty {name}");
            }
        }

        if pair.superseded && pair.kind == Kind::Session {
            bail!("pair {at} is superseded, which only a pair of notes can be");
        }

        let then = clock::format_utc(now.saturating_sub(u64::from(pair.days) * DAY_SECS));
        let new_name = format!("p{at:03}b");
        let old_name = format!("p{at:03}a");
        let old = match pair.kind {
            Kind::Notes => {
                let status = if pair.superseded {
                    "superseded"
                } else {
                    "active"
                };
                write(
                    &vault.join(format!("{old_name}.md")),
                    &note(&old_name, status, &then, None, &pair.old),
                )?;
                format!("vault/pairs/{old_name}.md")
            }
            Kind::Session => {
                let month = then.get(..7).unwrap_or_default();
                let rel = format!("eval/{month}/{old_name}.md");
                write(
                    &config.raw_dir().join(&rel),
                    &session(&old_name, &then, &pair.old),
                )?;
                format!("{SESSIONS}/{rel}")
            }
        };
        let supersedes = pair.superseded.then_some(old_name.as_str());
        write(
            &vault.join(format!("{new_name}.md")),
            &note(&new_name, "active", &today, supersedes, &pair.new),
        )?;
        placed.push(Placed {
            old,
            new: format!("vault/pairs/{new_name}.md"),
        });
    }

    Ok(placed)
}

fn note(name: &str, status: &str, date: &str, supersedes: Option<&str>, text: &str) -> String {
    let mut out = format!(
        "---\nname: {name}\ntype: learning\nscope: global\nstatus: {status}\ncreated: {date}\nupdated: {date}\n"
    );
    if let Some(old) = supersedes {
        let _ = writeln!(out, "supersedes: [{old}]");
    }

    let _ = write!(out, "---\n\n{text}\n");
    out
}

fn session(name: &str, date: &str, text: &str) -> String {
    format!(
        "---\nname: {name}\ntitle: {name}\ntype: session\nscope: global\nstatus: active\nsource: \"eval:session/{name}\"\nagent: eval\ncreated: {date}\nupdated: {date}\n---\n\n# {name}\n\n## assistant\n\n{text}\n"
    )
}

fn write(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }

    fs::write(path, content).with_context(|| format!("write {}", path.display()))
}

/// The failure of a run below the `newest_first` threshold
pub fn check(thresholds: &Thresholds, report: &Report) -> Option<String> {
    let min = thresholds.newest_first?;
    (report.share < min).then(|| format!("newest first {:.3} is below {min:.3}", report.share))
}

pub fn table(report: &Report) -> String {
    let mut out = format!(
        "newest first: {}/{} ({:.3})",
        report.first, report.pairs, report.share
    );
    for kind in &report.kinds {
        let _ = write!(out, "  {} {}/{}", kind.kind.name(), kind.first, kind.pairs);
    }

    out.push('\n');
    let place =
        |rank: Option<usize>| rank.map_or_else(|| "not found".to_string(), |at| format!("at {at}"));
    for case in report.cases.iter().filter(|case| case.new_rank != Some(1)) {
        let _ = writeln!(
            out,
            "  miss  {:?}  new {}, old {}",
            case.question,
            place(case.new_rank),
            place(case.old_rank)
        );
    }

    out
}

/// The history line of a run, `hash` being the digest of the set's file
pub fn entry(report: &Report, hash: &str) -> Entry {
    let mut numbers = vec![("newest first".to_string(), report.share)];
    for kind in &report.kinds {
        numbers.push((kind.kind.name().to_string(), kind.share));
    }

    let named: Vec<(&str, f64)> = numbers
        .iter()
        .map(|(name, value)| (name.as_str(), *value))
        .collect();
    Entry::new("newest", hash, None, &named)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::parse;

    const SAMPLE: &str = include_str!("../../tests/fixtures/newest.toml");

    fn fresh(pairs: &[Pair]) -> Report {
        let dir = tempfile::tempdir().unwrap();
        let config = temp_config(dir.path()).unwrap();
        let writer = Writer::open(&config).unwrap();
        evaluate(&config, &writer, pairs, None).unwrap()
    }

    #[test]
    fn the_sample_set_on_a_fresh_index_gives_known_counts() {
        let suite = parse("newest.toml", SAMPLE).unwrap();
        assert_eq!(suite.pairs.len(), 10);
        let report = fresh(&suite.pairs);
        let counts: Vec<(Kind, usize, usize)> = report
            .kinds
            .iter()
            .map(|kind| (kind.kind, kind.pairs, kind.first))
            .collect();
        assert_eq!(
            counts,
            [(Kind::Notes, 6, 5), (Kind::Session, 4, 4)],
            "{}",
            table(&report)
        );
        assert_eq!((report.pairs, report.first, report.share), (10, 9, 0.9));
        // By keyword alone a note a week newer does not pass the old one, which leads the list
        let missed: Vec<&CaseReport> = report
            .cases
            .iter()
            .filter(|case| case.new_rank != Some(1))
            .collect();
        assert_eq!(missed.len(), 1);
        assert!(missed[0].question.contains("fetch helper"), "{missed:?}");
        // Both statements of every pair are found, so each new one competed with its old one
        for case in &report.cases {
            assert!(
                case.new_rank.is_some() && case.old_rank.is_some(),
                "{case:?}"
            );
        }

        assert_eq!(check(&suite.thresholds, &report), None);
        let entry = entry(&report, "abc");
        assert_eq!(entry.set, "newest");
        assert_eq!(entry.numbers["newest first"], 0.9);
        assert_eq!(entry.numbers["session"], 1.0);
    }

    /// A pair of active notes, the old one written the same day
    fn pair() -> Pair {
        // The old note repeats the question's words, so by keyword alone it ranks first
        Pair {
            question: "which branch do release tags come from".to_string(),
            old: "Release tags come from the develop branch. Which branch do release tags come from: develop.".to_string(),
            new: "Release tags come from the trunk branch.".to_string(),
            kind: Kind::Notes,
            days: 0,
            superseded: false,
        }
    }

    #[test]
    fn a_superseded_note_ranks_below_the_note_that_replaced_it() {
        let unmarked = fresh(&[pair()]);
        assert_eq!(unmarked.cases[0].old_rank, Some(1), "{unmarked:?}");
        assert_eq!(unmarked.first, 0);
        assert!(table(&unmarked).contains("miss"), "{}", table(&unmarked));
        let thresholds = Thresholds {
            newest_first: Some(0.5),
            ..Thresholds::default()
        };
        assert_eq!(
            check(&thresholds, &unmarked).as_deref(),
            Some("newest first 0.000 is below 0.500")
        );

        let marked = fresh(&[Pair {
            superseded: true,
            ..pair()
        }]);
        let case = &marked.cases[0];
        assert_eq!(
            (case.new_rank, case.old_rank),
            (Some(1), Some(2)),
            "{case:?}"
        );
        assert_eq!(marked.first, 1);
    }

    #[test]
    fn a_pair_with_an_empty_statement_or_a_superseded_session_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let config = temp_config(dir.path()).unwrap();
        let mut empty = pair();
        empty.new = " ".to_string();
        assert!(write_pairs(&config, &[empty], clock::now_secs()).is_err());
        let mut session = pair();
        session.superseded = true;
        session.kind = Kind::Session;
        assert!(write_pairs(&config, &[session], clock::now_secs()).is_err());
        assert!(
            parse(
                "x",
                "[[pairs]]\nquestion = \"a\"\nold = \"b\"\nnew = \"c\"\nkind = \"blog\"\n"
            )
            .is_err()
        );
    }
}
