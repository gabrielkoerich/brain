//! `brain eval lost`: reads the debug log or the trace file of an eval run and says in which list
//! the gold items of the lost questions were, and which questions a base run found and this one lost

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use anyhow::{Context as _, Result};
use serde_json::Value;

use crate::eval::debug::{DEPTH, FOUND, Gold, QuestionLine};
use crate::eval::preflight::load_warning;
use crate::read::search::trace::RAN;

/// A run's question lines, whether its header or footer marks it as loaded, `None` when neither
/// says, and the rows of each list its trace kept
struct Run {
    lines: Vec<QuestionLine>,
    loaded: Option<bool>,
    depth: usize,
}

/// Reads a debug log or a trace file. Unknown lines are skipped
fn read(path: &Path) -> Result<Run> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut lines: Vec<QuestionLine> = Vec::new();
    let mut loaded = None;
    let mut depth = None;
    for (at, line) in text.lines().enumerate() {
        let value: Value = serde_json::from_str(line)
            .with_context(|| format!("{} line {} is not JSON", path.display(), at + 1))?;
        if let Some(mark) = value["load"]["loaded"].as_bool() {
            loaded = Some(loaded == Some(true) || mark);
        }
        if value["kind"] == "header"
            && let Some(rows) = value["search"]["trace_rows"].as_u64()
        {
            depth = usize::try_from(rows).ok();
        }
        if value["kind"] == "question" {
            lines.push(
                serde_json::from_value(value)
                    .with_context(|| format!("{} line {}", path.display(), at + 1))?,
            );
        }
    }
    // A trace file has no header, so its deepest rank stands in for the rows it kept
    let deepest = lines
        .iter()
        .flat_map(|line| &line.gold)
        .flat_map(|gold| gold.lists.values().flatten().copied())
        .max()
        .unwrap_or(0);
    Ok(Run {
        lines,
        loaded,
        depth: depth.unwrap_or(deepest.max(DEPTH)),
    })
}

fn keyword_only(lines: &[QuestionLine]) -> usize {
    lines.iter().filter(|line| line.vectors != RAN).count()
}

fn rank(rank: Option<usize>) -> String {
    rank.map_or_else(|| "-".to_string(), |rank| rank.to_string())
}

/// The last rank of each column of the lists table: the top 10, to 50, and to `depth` past 50
fn columns(depth: usize) -> Vec<usize> {
    let mut ends = vec![FOUND];
    for end in [DEPTH.min(depth), depth] {
        if end > *ends.last().unwrap_or(&0) {
            ends.push(end);
        }
    }
    ends
}

/// Per category, how many lost questions had a lost gold item in each list's top 10, at rank 11 to
/// 50, at 51 to `depth`, or not at all
fn lists_table(out: &mut String, lines: &[QuestionLine], depth: usize) {
    let ends = columns(depth);
    let mut by_category: BTreeMap<&str, Vec<&QuestionLine>> = BTreeMap::new();
    for line in lines {
        by_category.entry(&line.category).or_default().push(line);
    }
    for (category, lines) in by_category {
        let lost: Vec<&&QuestionLine> = lines.iter().filter(|line| !line.found()).collect();
        let _ = writeln!(
            out,
            "\ncategory {category}: {} of {} questions lost",
            lost.len(),
            lines.len()
        );
        let Some(first) = lost.first() else {
            continue;
        };
        let _ = write!(out, "{:<16}", "list");
        let mut from = 1;
        for end in &ends {
            let head = if from == 1 {
                format!("top{end}")
            } else {
                format!("{from}-{end}")
            };
            let _ = write!(out, " {head:>6}");
            from = end + 1;
        }
        let _ = writeln!(out, " {:>6}", "absent");
        for list in first.lists() {
            let ranks: Vec<Option<usize>> = lost.iter().map(|line| line.best_rank(list)).collect();
            let _ = write!(out, "{list:<16}");
            let mut from = 1;
            for end in &ends {
                let count = ranks
                    .iter()
                    .flatten()
                    .filter(|rank| (from..=*end).contains(*rank))
                    .count();
                let _ = write!(out, " {count:>6}");
                from = end + 1;
            }
            let absent = ranks.iter().filter(|rank| rank.is_none()).count();
            let _ = writeln!(out, " {absent:>6}");
        }
    }
}

/// The questions the base run found and this run lost, each with its gold ranks side by side
fn against(out: &mut String, lines: &[QuestionLine], base: &[QuestionLine]) {
    let before: HashMap<(&str, &str), &QuestionLine> = base
        .iter()
        .map(|line| ((line.conversation.as_str(), line.question.as_str()), line))
        .collect();
    let pairs: Vec<(&QuestionLine, &QuestionLine)> = lines
        .iter()
        .filter_map(|line| {
            let was = before.get(&(line.conversation.as_str(), line.question.as_str()))?;
            Some((line, *was))
        })
        .collect();
    let differ = pairs
        .iter()
        .filter(|(now, was)| (now.vectors == RAN) != (was.vectors == RAN))
        .count();
    let _ = writeln!(
        out,
        "\nsearched without vectors: {} of {} in this run, {} of {} in the base run",
        keyword_only(lines),
        lines.len(),
        keyword_only(base),
        base.len()
    );
    if differ > 0 {
        let _ = writeln!(
            out,
            "WARNING: {differ} questions ran with vectors in one run and without in the other, so their ranks do not compare"
        );
    }
    let lost: Vec<&(&QuestionLine, &QuestionLine)> = pairs
        .iter()
        .filter(|(now, was)| was.found() && !now.found())
        .collect();
    let _ = writeln!(
        out,
        "\nfound in the base run and lost in this one: {}",
        lost.len()
    );
    for (now, was) in lost {
        let _ = writeln!(
            out,
            "\n{} [{}] {}",
            now.conversation, now.category, now.question
        );
        if now.vectors != was.vectors {
            let _ = writeln!(
                out,
                "  VECTORS DIFFER: base {}, now {}",
                was.vectors, now.vectors
            );
        }
        for gold in now.lost_gold() {
            let old: Option<&Gold> = was.gold(&gold.id);
            let _ = writeln!(
                out,
                "  {:<16} {:>5} {:>5}\n  {:<16} {:>5} {:>5}",
                gold.id,
                "base",
                "now",
                "hits",
                rank(old.and_then(|old| old.rank)),
                rank(gold.rank)
            );
            for (list, at) in &gold.lists {
                let was_at = old.and_then(|old| old.lists.get(list).copied().flatten());
                if at.is_some() || was_at.is_some() {
                    let _ = writeln!(out, "  {list:<16} {:>5} {:>5}", rank(was_at), rank(*at));
                }
            }
        }
    }
}

/// The text `brain eval lost` prints for the run at `run`, against the one at `base` when given
pub fn report(run: &Path, base: Option<&Path>) -> Result<String> {
    let Run {
        lines,
        loaded,
        depth,
    } = read(run)?;
    let base = base.map(read).transpose()?;
    let mut runs = vec![("this run", loaded)];
    if let Some(base) = &base {
        runs.push(("the base run", base.loaded));
    }
    let mut out = load_warning(&runs).map_or_else(String::new, |warning| format!("{warning}\n\n"));
    let _ = writeln!(
        out,
        "{} questions, {} lost, {} searched without vectors",
        lines.len(),
        lines.iter().filter(|line| !line.found()).count(),
        keyword_only(&lines)
    );
    lists_table(&mut out, &lines, depth);
    if let Some(base) = &base {
        against(&mut out, &lines, &base.lines);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn line(question: &str, category: &str, vectors: &str, gold: &Value) -> String {
        json!({
            "kind": "question",
            "conversation": "conv-1",
            "question": question,
            "category": category,
            "gold": gold,
            "vectors": vectors,
            "reranked": true,
            "rows": {"sessions": 50, "vector_sessions": 50},
            "ms": {"total": 12},
        })
        .to_string()
    }

    fn gold(rank: Option<usize>, sessions: Option<usize>, vectors: Option<usize>) -> Value {
        json!([{
            "id": "D1:1",
            "rank": rank,
            "lists": {"sessions": sessions, "vector_sessions": vectors},
        }])
    }

    #[test]
    fn a_deeper_run_splits_the_lost_gold_at_rank_50_and_at_its_depth() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("sessions.jsonl");
        fs::write(
            &run,
            [
                json!({"kind": "header", "set": "sessions", "search": {"trace_rows": 500}})
                    .to_string(),
                line(
                    "in the top 10",
                    "sessions",
                    "ran",
                    &gold(None, Some(3), None),
                ),
                line(
                    "past 50",
                    "sessions",
                    "ran",
                    &gold(None, Some(40), Some(200)),
                ),
                line(
                    "only deep",
                    "sessions",
                    "ran",
                    &gold(None, Some(51), Some(500)),
                ),
                line("found", "sessions", "ran", &gold(Some(1), Some(1), Some(1))),
            ]
            .join("\n"),
        )
        .unwrap();
        let want = concat!(
            "4 questions, 3 lost, 0 searched without vectors\n",
            "\n",
            "category sessions: 3 of 4 questions lost\n",
            "list              top10  11-50 51-500 absent\n",
            "sessions              1      1      1      0\n",
            "vector_sessions       0      0      2      1\n",
        );
        assert_eq!(report(&run, None).unwrap(), want);

        // The default depth keeps the two columns it had, and a shallow one cuts them short
        assert_eq!(columns(DEPTH), [FOUND, DEPTH]);
        assert_eq!(columns(20), [FOUND, 20]);
        assert_eq!(columns(5), [FOUND]);
    }

    #[test]
    fn the_report_counts_where_the_lost_gold_was_and_flags_runs_that_differ_in_vectors() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base.jsonl");
        let run = dir.path().join("run.jsonl");
        fs::write(
            &base,
            [
                json!({"kind": "header", "set": "locomo"}).to_string(),
                line(
                    "found then lost",
                    "1",
                    "ran",
                    &gold(Some(2), Some(4), Some(1)),
                ),
                line("lost in both", "1", "ran", &gold(None, Some(30), None)),
                line(
                    "found in both",
                    "2",
                    "ran",
                    &gold(Some(1), Some(1), Some(1)),
                ),
                json!({"kind": "footer", "questions": 3}).to_string(),
            ]
            .join("\n"),
        )
        .unwrap();
        fs::write(
            &run,
            [
                line(
                    "found then lost",
                    "1",
                    "query vector late",
                    &gold(Some(14), Some(6), None),
                ),
                line("lost in both", "1", "ran", &gold(None, Some(30), None)),
                line(
                    "found in both",
                    "2",
                    "ran",
                    &gold(Some(1), Some(1), Some(1)),
                ),
            ]
            .join("\n"),
        )
        .unwrap();

        // One gold session at rank 6 of the session list, one at rank 30, and neither in the vectors
        let alone = concat!(
            "3 questions, 2 lost, 1 searched without vectors\n",
            "\n",
            "category 1: 2 of 2 questions lost\n",
            "list              top10  11-50 absent\n",
            "sessions              1      1      0\n",
            "vector_sessions       0      0      2\n",
            "\n",
            "category 2: 0 of 1 questions lost\n",
        );
        assert_eq!(report(&run, None).unwrap(), alone);
        let both = concat!(
            "3 questions, 2 lost, 1 searched without vectors\n",
            "\n",
            "category 1: 2 of 2 questions lost\n",
            "list              top10  11-50 absent\n",
            "sessions              1      1      0\n",
            "vector_sessions       0      0      2\n",
            "\n",
            "category 2: 0 of 1 questions lost\n",
            "\n",
            "searched without vectors: 1 of 3 in this run, 0 of 3 in the base run\n",
            "WARNING: 1 questions ran with vectors in one run and without in the other, so their ranks do not compare\n",
            "\n",
            "found in the base run and lost in this one: 1\n",
            "\n",
            "conv-1 [1] found then lost\n",
            "  VECTORS DIFFER: base ran, now query vector late\n",
            "  D1:1              base   now\n",
            "  hits                 2    14\n",
            "  sessions             4     6\n",
            "  vector_sessions      1     -\n",
        );
        assert_eq!(report(&run, Some(&base)).unwrap(), both);

        // The base run was forced on a busy machine
        let forced = dir.path().join("forced.jsonl");
        fs::write(
            &forced,
            json!({"kind": "header", "load": {"loaded": true}}).to_string(),
        )
        .unwrap();
        let warned = report(&run, Some(&forced)).unwrap();
        assert!(
            warned.starts_with("WARNING: the base run ran on a busy machine (loaded: true). A loaded run is not a number to report\n\n3 questions"),
            "{warned}"
        );
        fs::write(
            &forced,
            [
                json!({"kind": "header", "load": {"loaded": false}}).to_string(),
                json!({"kind": "footer", "load": {"loaded": true}}).to_string(),
            ]
            .join("\n"),
        )
        .unwrap();
        assert!(
            report(&forced, None)
                .unwrap()
                .starts_with("WARNING: this run"),
            "an ML job that took the lock during the run marks the footer"
        );
    }
}
