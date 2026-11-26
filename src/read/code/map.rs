//! Ranked answers from the code index: the repo map, definitions, references and the neighbours of a file

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use rusqlite::OptionalExtension;
use serde_json::json;

use super::tags::Lang;
use super::{CodeIndex, Inline, Snapshot};
use crate::store::graph::{Edge as Link, Graph};

const DAMPING: f64 = 0.85;
const ITERATIONS: usize = 100;
const CONVERGED: f64 = 1e-9;
/// `code_where` lists this many definitions at most
const WHERE_MAX: usize = 20;
pub const REFS_DEFAULT: usize = 50;
const REFS_MAX: usize = 500;
pub const BUDGET_DEFAULT: usize = 1024;
const BUDGET_MIN: usize = 128;
const BUDGET_MAX: usize = 16_384;
/// `code_related` lists this many files each way, with this many names each
const RELATED_MAX: usize = 10;
const RELATED_NAMES: usize = 4;
/// A reference line longer than this is cut
const LINE_CHARS: usize = 160;
/// Rankings kept per process, keyed by view and focus
const RANKS_KEPT: usize = 16;
/// File graphs kept per process, keyed by view
const GRAPHS_KEPT: usize = 4;
/// Part of a stored ranking's key, raised when the weights change so an old ranking is not read
const RANK_VERSION: u32 = 2;
/// Code runs about 3 to 4 characters per token, so 3 keeps a map inside its budget
const CHARS_PER_TOKEN: usize = 3;

/// The files and definitions of a view by rank, best first
pub(crate) struct Ranked {
    files: HashMap<String, f64>,
    defs: Vec<(String, String)>,
}

impl Ranked {
    fn file(&self, path: &str) -> f64 {
        self.files.get(path).copied().unwrap_or(0.0)
    }
}

/// One referencing file, one defining file and the name that joins them
struct Edge {
    from: String,
    to: String,
    name: String,
    uses: u32,
    spread: Spread,
}

/// How many files define a name and how many reference it, out of the view's files
#[derive(Clone, Copy)]
struct Spread {
    definers: u32,
    referrers: u32,
    files: usize,
    /// See `edges`
    untyped: bool,
    /// Every use is a call through a value, as in `v.len()`
    dotted: bool,
}

/**
 * The edge weights: a name the query mentions x10, a long snake or camel case name x10, a
 * `_private` name x0.1, and a name defined in more than 5 files x0.1. A call through a value gets
 * x ln(files / files that reference it), since tags match by name and the std methods every file
 * calls, such as `len` and `map`, would otherwise link every file to the one file that defines a
 * method of that name. An untyped edge, see `edges`, gets x0.1 for the same reason
 **/
fn weight(name: &str, spread: Spread, mentioned: &HashSet<String>) -> f64 {
    let mut mul = 1.0;
    if mentioned.contains(name) {
        mul *= 10.0;
    }

    let snake = (name.contains('_') || name.contains('-')) && name.chars().any(char::is_alphabetic);
    let camel = name.chars().any(char::is_uppercase) && name.chars().any(char::is_lowercase);
    if (snake || camel) && name.chars().count() >= 8 {
        mul *= 10.0;
    }

    if name.starts_with('_') {
        mul *= 0.1;
    }

    if spread.definers > 5 {
        mul *= 0.1;
    }

    if spread.untyped {
        mul *= 0.1;
    }

    if !spread.dotted {
        return mul;
    }

    mul * (count(spread.files) / f64::from(spread.referrers.max(1)))
        .ln()
        .max(0.0)
}

/// The identifiers in a query, which raise the names they match and the files named like them
fn words(query: Option<&str>) -> HashSet<String> {
    query
        .unwrap_or_default()
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|word| word.chars().count() >= 2)
        .map(str::to_string)
        .collect()
}

/**
 * Every edge of the view's file graph: a reference in one file to a name another file defines. A
 * file's reference to a name it defines itself stays inside it. A module declaration is left out,
 * since `db::open` names `src/db.rs` and not the file that says `mod db`, so each file defines its
 * module name instead. A private Rust item has no edge, since no other file can name it, and nor
 * has a free function that a file only calls through a value, as in `v.push()`. An edge is untyped
 * when the name is only a method in the defining file and the referencing file names none of that
 * file's types. An untyped call through a value has no edge, since `PageRank` sends a file with few
 * edges down it at any weight. Files of two languages share no edge
 **/
fn edges(snap: &Snapshot) -> Result<Vec<Edge>> {
    let mut stmt = snap.conn.prepare(
        "WITH o AS MATERIALIZED (SELECT path, name, min(kind = 'method') AS method FROM temp.vt
                                 WHERE role = 'def' AND kind <> 'module'
                                  AND (path NOT LIKE '%.rs' OR sig LIKE 'pub%')
                                 GROUP BY path, name),
              d AS MATERIALIZED (SELECT path, name, method FROM o
                                 UNION ALL SELECT m.path, m.name, 0 FROM temp.vm AS m
                                 WHERE NOT EXISTS (SELECT 1 FROM o
                                                   WHERE o.path = m.path AND o.name = m.name)),
              n AS (SELECT name, count(*) AS definers FROM d GROUP BY name),
              r AS MATERIALIZED (SELECT path, name, count(*) AS uses,
                                        min(kind = 'method') AS dotted FROM temp.vt
                                 WHERE role = 'ref' AND name IN (SELECT name FROM n)
                                 GROUP BY path, name),
              c AS (SELECT name, count(*) AS referrers FROM r GROUP BY name),
              t AS MATERIALIZED (SELECT DISTINCT r.path AS src, k.path AS dst FROM r
                                 JOIN temp.vt AS k ON k.name = r.name AND k.role = 'def'
                                  AND k.kind IN ('class', 'interface'))
         SELECT r.path, d.path, r.name, r.uses, n.definers, c.referrers, d.method AND t.src IS NULL,
                r.dotted
         FROM r JOIN d ON d.name = r.name JOIN n ON n.name = r.name JOIN c ON c.name = r.name
         LEFT JOIN t ON t.src = r.path AND t.dst = d.path
         LEFT JOIN d AS own ON own.path = r.path AND own.name = r.name
         WHERE r.path <> d.path AND own.path IS NULL AND (d.method OR NOT r.dotted)
           AND NOT (r.dotted AND d.method AND t.src IS NULL)",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(Edge {
            from: row.get(0)?,
            to: row.get(1)?,
            name: row.get(2)?,
            uses: row.get(3)?,
            spread: Spread {
                definers: row.get(4)?,
                referrers: row.get(5)?,
                files: snap.files().len(),
                untyped: row.get(6)?,
                dotted: row.get(7)?,
            },
        })
    })?;
    let mut edges: Vec<Edge> = rows.collect::<rusqlite::Result<_>>()?;
    edges.retain(|edge| family(&edge.from) == family(&edge.to));
    Ok(edges)
}

/// Files that can name each other's definitions: TypeScript, TSX and JavaScript are one family
fn family(path: &str) -> Option<Lang> {
    super::indexable(path).map(|lang| match lang {
        Lang::Tsx | Lang::JavaScript => Lang::TypeScript,
        other => other,
    })
}

/**
 * The file graph of a view: a node per file in path order, and an edge from a referencing file to a
 * defining file per name, with the name as its kind and its weight with no query words
 **/
pub(crate) struct FileGraph {
    paths: Vec<String>,
    nodes: HashMap<String, u32>,
    names: Vec<String>,
    kinds: HashMap<String, u32>,
    graph: Graph,
}

impl FileGraph {
    #[expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        reason = "an edge weight needs no more than f32 precision"
    )]
    fn build(snap: &Snapshot) -> Result<Self> {
        let paths: Vec<String> = snap.files().keys().cloned().collect();
        let nodes: HashMap<String, u32> = paths
            .iter()
            .enumerate()
            .map(|(at, path)| Ok((path.clone(), u32::try_from(at)?)))
            .collect::<Result<_>>()?;
        let (mut names, mut kinds) = (Vec::new(), HashMap::new());
        let none = HashSet::new();
        let mut pairs = Vec::new();
        for edge in edges(snap)? {
            let (Some(from), Some(to)) = (nodes.get(&edge.from), nodes.get(&edge.to)) else {
                continue;
            };
            let kind = if let Some(kind) = kinds.get(&edge.name) {
                *kind
            } else {
                let kind = u32::try_from(names.len())?;
                kinds.insert(edge.name.clone(), kind);
                names.push(edge.name.clone());
                kind
            };
            let weight = weight(&edge.name, edge.spread, &none) * f64::from(edge.uses).sqrt();
            pairs.push((
                *from,
                Link {
                    node: *to,
                    kind,
                    weight: weight as f32,
                },
            ));
        }
        Ok(Self {
            graph: Graph::new(paths.len(), pairs),
            paths,
            nodes,
            names,
            kinds,
        })
    }

    fn path(&self, node: u32) -> &str {
        &self.paths[usize::try_from(node).expect("a u32 fits in a usize")]
    }

    fn name(&self, kind: u32) -> &str {
        &self.names[usize::try_from(kind).expect("a u32 fits in a usize")]
    }

    /// The files whose references to `name` resolve to another file, by walking into every file
    #[cfg(test)]
    fn callers(&self, name: &str) -> Vec<String> {
        let Some(kind) = self.kinds.get(name) else {
            return Vec::new();
        };
        let mut found: Vec<String> = (0..self.graph.nodes())
            .flat_map(|to| self.graph.incoming(u32::try_from(to).expect("fits")))
            .filter(|edge| edge.kind == *kind)
            .map(|edge| self.path(edge.node).to_string())
            .collect();
        found.sort();
        found.dedup();
        found
    }

    /**
     * Personalized `PageRank` over the reference graph of files, then each file's rank shared out
     * over the names it references. The walk restarts at the focus files, the edited files and the
     * files that define or are named like a word of the query, or anywhere when there are none
     **/
    fn rank(
        &self,
        snap: &Snapshot,
        focus: &[String],
        mentioned: &HashSet<String>,
    ) -> Result<Ranked> {
        let raised: HashSet<u32> = mentioned
            .iter()
            .filter_map(|word| self.kinds.get(word).copied())
            .collect();
        let weigh = |_: u32, edge: &Link| {
            let w = f64::from(edge.weight);
            if raised.contains(&edge.kind) {
                w * 10.0
            } else {
                w
            }
        };

        let mut start: HashSet<u32> = focus
            .iter()
            .map(String::as_str)
            .chain(snap.dirty())
            .filter_map(|path| self.nodes.get(path).copied())
            .collect();
        if !mentioned.is_empty() {
            let mut defined = snap.conn.prepare_cached(
                "SELECT DISTINCT path FROM temp.vt WHERE role = 'def' AND name = ?1",
            )?;
            for word in mentioned {
                for path in defined.query_map([word], |row| row.get::<_, String>(0))? {
                    if let Some(node) = self.nodes.get(path?.as_str()) {
                        start.insert(*node);
                    }
                }
            }
            let lower: HashSet<String> = mentioned.iter().map(|word| word.to_lowercase()).collect();
            for (path, node) in &self.nodes {
                let named = path.to_lowercase().split('/').any(|part| {
                    let stem = part.split_once('.').map_or(part, |(stem, _)| stem);
                    lower.contains(stem)
                });
                if named {
                    start.insert(*node);
                }
            }
        }
        let n = self.paths.len();
        let restart: Vec<f64> = if start.is_empty() {
            vec![1.0 / count(n.max(1)); n]
        } else {
            let share = 1.0 / count(start.len());
            (0..n)
                .map(|i| {
                    if u32::try_from(i).is_ok_and(|node| start.contains(&node)) {
                        share
                    } else {
                        0.0
                    }
                })
                .collect()
        };
        let ranks = self
            .graph
            .pagerank(&restart, weigh, DAMPING, ITERATIONS, CONVERGED);

        let mut defs: HashMap<(&str, &str), f64> = HashMap::new();
        for (from, rank) in ranks.iter().enumerate() {
            let row = self.graph.out(u32::try_from(from)?);
            let total: f64 = row.iter().map(|edge| weigh(0, edge)).sum();
            if total > 0.0 {
                for edge in row {
                    *defs
                        .entry((self.path(edge.node), self.name(edge.kind)))
                        .or_default() += rank * weigh(0, edge) / total;
                }
            }
        }
        let mut defs: Vec<((&str, &str), f64)> = defs.into_iter().collect();
        defs.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(Ranked {
            files: self.paths.iter().cloned().zip(ranks).collect(),
            defs: defs
                .into_iter()
                .map(|((path, name), _)| (path.to_string(), name.to_string()))
                .collect(),
        })
    }

    /// The files `file` uses and the files that use it, best first, each with its heaviest names
    fn neighbours(&self, file: &str) -> [Vec<(String, Vec<String>)>; 2] {
        let node = self.nodes[file];
        [
            self.ends(self.graph.out(node).iter().copied()),
            self.ends(self.graph.incoming(node).into_iter()),
        ]
    }

    /// The other ends of some edges, best first, each with its heaviest names
    fn ends(&self, edges: impl Iterator<Item = Link>) -> Vec<(String, Vec<String>)> {
        let mut found: HashMap<u32, Weighed<'_>> = HashMap::new();
        for edge in edges {
            let w = f64::from(edge.weight);
            let entry = found.entry(edge.node).or_default();
            entry.0 += w;
            entry.1.push((w, self.name(edge.kind)));
        }
        let mut list: Vec<(&str, Weighed<'_>)> = found
            .into_iter()
            .map(|(node, weighed)| (self.path(node), weighed))
            .collect();
        list.sort_by(|a, b| b.1.0.total_cmp(&a.1.0).then_with(|| a.0.cmp(b.0)));
        list.into_iter()
            .map(|(path, (_, mut names))| {
                names.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
                let names = names
                    .into_iter()
                    .take(RELATED_NAMES)
                    .map(|(_, name)| name.to_string())
                    .collect();
                (path.to_string(), names)
            })
            .collect()
    }
}

/// A file's total weight and its names with their weights
type Weighed<'a> = (f64, Vec<(f64, &'a str)>);

/// A count as a float, exact up to `u32::MAX`
fn count(n: usize) -> f64 {
    f64::from(u32::try_from(n).unwrap_or(u32::MAX))
}

pub(super) fn tokens(text: &str) -> usize {
    text.chars().count().div_ceil(CHARS_PER_TOKEN)
}

/**
 * The definitions of `ranked` that fit `budget` tokens, with `tail` after the last file. A binary
 * search finds the most definitions that fit
 **/
pub(super) fn render(
    snap: &Snapshot,
    ranked: &Ranked,
    budget: usize,
    tail: &str,
) -> Result<String> {
    let mut lines: HashMap<(String, String), Vec<(u32, String)>> = HashMap::new();
    {
        let mut stmt = snap
            .conn
            .prepare("SELECT path, name, line, sig FROM temp.vt WHERE role = 'def'")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, u32>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (path, name, line, sig) = row?;
            lines.entry((path, name)).or_default().push((line, sig));
        }
    }
    // Definitions no other file references follow, by file rank, so a map is never empty
    let listed: HashSet<&(String, String)> = ranked.defs.iter().collect();
    let mut rest: Vec<&(String, String)> =
        lines.keys().filter(|key| !listed.contains(key)).collect();
    rest.sort_by(|a, b| {
        ranked
            .file(&b.0)
            .total_cmp(&ranked.file(&a.0))
            .then_with(|| (&a.0, lines[*a][0].0).cmp(&(&b.0, lines[*b][0].0)))
    });
    let entries: Vec<(&str, &[(u32, String)])> = ranked
        .defs
        .iter()
        .chain(rest)
        .filter_map(|key| lines.get(key).map(|rows| (key.0.as_str(), rows.as_slice())))
        .collect();
    let draw = |count: usize| {
        let mut files: Vec<&str> = Vec::new();
        let mut by_file: HashMap<&str, BTreeMap<u32, &str>> = HashMap::new();
        for (path, rows) in &entries[..count] {
            let shown = by_file.entry(path).or_insert_with(|| {
                files.push(path);
                BTreeMap::new()
            });
            for (line, sig) in *rows {
                shown.insert(*line, sig);
            }
        }
        files.sort_by(|a, b| {
            ranked
                .file(b)
                .total_cmp(&ranked.file(a))
                .then_with(|| a.cmp(b))
        });
        let mut text = String::new();
        for path in files {
            let _ = writeln!(text, "{path}:");
            let mut last = 0;
            for (line, sig) in &by_file[path] {
                if *line > last + 1 {
                    text.push_str("⋮\n");
                }
                let _ = writeln!(text, "{line}│{sig}");
                last = *line;
            }
            text.push_str("⋮\n");
        }
        text.push_str(tail);
        text
    };
    let budget = budget.clamp(BUDGET_MIN, BUDGET_MAX);
    let fit = most_that_fit(entries.len(), budget, |count| tokens(&draw(count)));
    Ok(draw(fit))
}

/// The most entries whose render costs at most `budget` tokens, by binary search. Each entry costs
/// at least one token, so no more than `budget` entries can fit and the first probes stay small
fn most_that_fit(entries: usize, budget: usize, cost: impl Fn(usize) -> usize) -> usize {
    let (mut lo, mut hi) = (0, entries.min(budget));
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if cost(mid) <= budget {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/**
 * Each ref row with the text of its line. The rows come grouped by file, so only the text of the
 * file being read is held and the next file's text replaces it
 **/
fn ref_lines<S: AsRef<[u8]>>(
    rows: &[(String, u32)],
    mut load: impl FnMut(&str) -> Option<S>,
) -> Vec<(&str, u32, String)> {
    let mut current: Option<(&str, Option<S>)> = None;
    let mut found = Vec::with_capacity(rows.len());
    for (path, line) in rows {
        if current.as_ref().is_none_or(|(held, _)| *held != path) {
            // Drop the last file's text before the next one loads
            drop(current.take());
            current = Some((path, load(path)));
        }
        let said = current
            .as_ref()
            .and_then(|(_, source)| source.as_ref())
            .and_then(|bytes| {
                String::from_utf8_lossy(bytes.as_ref())
                    .lines()
                    .nth(usize::try_from(*line).ok()?.checked_sub(1)?)
                    .map(|text| text.trim().chars().take(LINE_CHARS).collect::<String>())
            })
            .unwrap_or_default();
        found.push((path.as_str(), *line, said));
    }
    found
}

impl CodeIndex {
    /// A snapshot that has tags to answer from, or an error that sends the agent to grep
    fn answerable(&self, dir: &Path, focus: &[String]) -> Result<Snapshot> {
        let snap = self.snapshot(dir, focus, Inline::Parse)?;
        if snap.files().is_empty() {
            bail!(
                "{} has no files the code index reads, use grep",
                snap.worktree().display()
            );
        }

        if snap.ready() == 0 {
            bail!(
                "the code index of {} is not built yet and is indexing now, use grep for this one",
                snap.worktree().display()
            );
        }

        Ok(snap)
    }

    /**
     * The file graph of a snapshot, built once per view and readiness. A partial view parses its
     * focus files in memory, so its graph is kept per focus too
     **/
    pub(super) fn file_graph(&self, snap: &Snapshot) -> Result<Arc<FileGraph>> {
        let mut focus: Vec<&String> = if snap.complete() {
            Vec::new()
        } else {
            snap.focus.iter().collect()
        };
        focus.sort();
        let key = serde_json::to_string(&(snap.key(), snap.ready(), snap.status(), &focus))?;
        let cached = self
            .graphs
            .lock()
            .map_err(|_| anyhow!("graph cache poisoned"))?
            .iter()
            .find(|(at, _)| *at == key)
            .map(|(_, files)| Arc::clone(files));
        if let Some(files) = cached {
            return Ok(files);
        }

        let files = Arc::new(FileGraph::build(snap)?);
        let mut graphs = self
            .graphs
            .lock()
            .map_err(|_| anyhow!("graph cache poisoned"))?;
        graphs.push((key, Arc::clone(&files)));
        if graphs.len() > GRAPHS_KEPT {
            graphs.remove(0);
        }

        Ok(files)
    }

    /// The ranking of a snapshot, computed once per view, readiness, focus and query words
    pub(super) fn ranked(
        &self,
        snap: &Snapshot,
        focus: &[String],
        mentioned: &HashSet<String>,
    ) -> Result<Arc<Ranked>> {
        let mut focus: Vec<&String> = focus.iter().collect();
        focus.sort();
        let mut words: Vec<&String> = mentioned.iter().collect();
        words.sort();
        let key =
            serde_json::to_string(&(snap.key(), snap.ready(), snap.status(), &focus, &words))?;
        let cached = self
            .ranks
            .lock()
            .map_err(|_| anyhow!("rank cache poisoned"))?
            .iter()
            .find(|(at, _)| *at == key)
            .map(|(_, ranked)| Arc::clone(ranked));
        if let Some(ranked) = cached {
            return Ok(ranked);
        }

        let focus: Vec<String> = focus.into_iter().cloned().collect();
        let files = self.file_graph(snap)?;
        let ranked = Arc::new(files.rank(snap, &focus, mentioned)?);
        let mut ranks = self
            .ranks
            .lock()
            .map_err(|_| anyhow!("rank cache poisoned"))?;
        ranks.push((key, Arc::clone(&ranked)));
        if ranks.len() > RANKS_KEPT {
            ranks.remove(0);
        }

        Ok(ranked)
    }

    /**
     * The file ranks with no focus, which order `code_where` and `code_refs`. A complete view's
     * ranking is stored in `ranks` by the indexer, so a query reads one row instead of ranking
     **/
    pub(super) fn file_ranks(&self, snap: &Snapshot) -> Result<HashMap<String, f64>> {
        let key = format!("{RANK_VERSION}:{}", snap.key());
        if snap.complete() {
            let stored: Option<String> = snap
                .conn
                .query_row("SELECT ranks FROM ranks WHERE files = ?1", [&key], |row| {
                    row.get(0)
                })
                .optional()?;
            if let Some(stored) = stored {
                return Ok(serde_json::from_str(&stored)?);
            }
        }

        let ranked = self.ranked(snap, &[], &HashSet::new())?;
        if snap.complete() && snap.writable() {
            snap.conn.execute(
                "INSERT OR REPLACE INTO ranks (files, worktree, ranks, used_at) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![
                    key,
                    snap.worktree().to_string_lossy(),
                    serde_json::to_string(&ranked.files)?,
                    super::now_nanos()
                ],
            )?;
            super::keep_ranks(&snap.conn, &snap.worktree().to_string_lossy())?;
        }

        Ok(ranked.files.clone())
    }

    /**
     * The repo map: the best ranked definitions under their file headers, files by `PageRank` and
     * lines in file order, with `⋮` where lines are left out. A binary search finds the most
     * definitions that fit `budget` tokens
     **/
    pub fn map(
        &self,
        dir: &Path,
        focus: &[String],
        query: Option<&str>,
        budget: usize,
    ) -> Result<String> {
        let snap = self.answerable(dir, focus)?;
        let mentioned = words(query);
        let ranked = self.ranked(&snap, &snap.focus, &mentioned)?;
        render(&snap, &ranked, budget, &snap.status())
    }

    /// Up to 20 definitions of `symbol` as `path:line kind signature`, the best ranked file first
    pub fn where_is(&self, dir: &Path, symbol: &str) -> Result<String> {
        let snap = self.answerable(dir, &[])?;
        let ranks = self.file_ranks(&snap)?;
        let file = |path: &str| ranks.get(path).copied().unwrap_or(0.0);
        let mut rows: Vec<(String, u32, String, String)> = snap
            .conn
            .prepare_cached(
                "SELECT path, line, kind, sig FROM temp.vt WHERE role = 'def' AND name = ?1",
            )?
            .query_map([symbol], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        rows.sort_by(|a, b| {
            file(&b.0)
                .total_cmp(&file(&a.0))
                .then_with(|| (&a.0, a.1).cmp(&(&b.0, b.1)))
        });
        let mut text = String::new();
        if rows.is_empty() {
            let _ = writeln!(text, "no definition named {symbol}");
        }
        for (path, line, kind, sig) in rows.iter().take(WHERE_MAX) {
            let _ = writeln!(text, "{path}:{line} {kind} {sig}");
        }
        if rows.len() > WHERE_MAX {
            let _ = writeln!(text, "{} more not shown", rows.len() - WHERE_MAX);
        }
        text.push_str(&snap.status());
        Ok(text)
    }

    /// The references to `symbol` as `path:line` and the line, matched by name alone
    pub fn refs(&self, dir: &Path, symbol: &str, limit: usize) -> Result<String> {
        let snap = self.answerable(dir, &[])?;
        let ranks = self.file_ranks(&snap)?;
        let file = |path: &str| ranks.get(path).copied().unwrap_or(0.0);
        let mut rows: Vec<(String, u32)> = snap
            .conn
            .prepare_cached("SELECT path, line FROM temp.vt WHERE role = 'ref' AND name = ?1")?
            .query_map([symbol], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        rows.sort_by(|a, b| file(&b.0).total_cmp(&file(&a.0)).then_with(|| a.cmp(b)));
        rows.dedup();
        let limit = limit.clamp(1, REFS_MAX);
        let mut text = String::new();
        let shown = rows.len().min(limit);
        let _ = writeln!(
            text,
            "{} references to {symbol}, showing {shown}, name-based, may include same-name symbols",
            rows.len()
        );
        for (path, line, said) in ref_lines(&rows[..shown], |path| snap.text(path)) {
            let _ = writeln!(text, "{path}:{line} {said}");
        }
        text.push_str(&snap.status());
        Ok(text)
    }

    /// The files `file` uses and the files that use it, one hop, by the weight of the names they share
    pub fn related(&self, dir: &Path, file: &str) -> Result<String> {
        let snap = self.answerable(dir, &[])?;
        let file = super::relative(snap.worktree(), file);
        if !snap.files().contains_key(&file) {
            bail!(
                "{file} is not a file the code index reads in {}",
                snap.worktree().display()
            );
        }

        let [uses, used_by] = self.file_graph(&snap)?.neighbours(&file);
        let mut text = String::new();
        for (title, list) in [
            (format!("{file} uses:"), uses),
            ("used by:".to_string(), used_by),
        ] {
            let _ = writeln!(text, "{title}");
            if list.is_empty() {
                text.push_str("  none\n");
            }
            for (path, names) in list.iter().take(RELATED_MAX) {
                let _ = writeln!(text, "  {path}: {}", names.join(", "));
            }
            if list.len() > RELATED_MAX {
                let _ = writeln!(text, "  {} more not shown", list.len() - RELATED_MAX);
            }
        }
        text.push_str(&snap.status());
        Ok(text)
    }
}

/// The tools the bridge answers from the local code index, never sent to the server
pub const TOOLS: [&str; 4] = ["code_map", "code_where", "code_refs", "code_related"];

const STATUS_NOTE: &str = "The answer ends with `index: complete`, `index: partial N/M files` or `index: stale since <sha>`. When it is partial or stale, or the call fails, check with grep.";

/// The definitions of `TOOLS` for `tools/list`
pub fn tool_list() -> Vec<serde_json::Value> {
    vec![
        json!({
            "name": "code_map",
            "description": format!("A map of the repo of this session: the files and definitions that matter most, ranked by how the code uses them, cut to a token budget. Call it first in a repo you do not know. focus_files and query raise the files and names they name. {STATUS_NOTE}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "focus_files": { "type": "array", "items": { "type": "string" }, "description": "Files you work on, relative to the repo root" },
                    "query": { "type": "string", "description": "Words or identifiers of the task" },
                    "budget": { "type": "integer", "description": "Token budget, 1024 by default" }
                }
            }
        }),
        json!({
            "name": "code_where",
            "description": format!("Where a symbol is defined in the repo of this session: up to 20 rows of `path:line kind signature`, the most used file first. {STATUS_NOTE}"),
            "inputSchema": {
                "type": "object",
                "properties": { "symbol": { "type": "string" } },
                "required": ["symbol"]
            }
        }),
        json!({
            "name": "code_refs",
            "description": format!("The lines in the repo of this session that use a symbol, as `path:line` and the line. Matched by name, so it can include other symbols with the same name. {STATUS_NOTE}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "symbol": { "type": "string" },
                    "limit": { "type": "integer", "description": "Rows at most, 50 by default" }
                },
                "required": ["symbol"]
            }
        }),
        json!({
            "name": "code_related",
            "description": format!("The files a file uses and the files that use it, one hop, ranked by the names they share. {STATUS_NOTE}"),
            "inputSchema": {
                "type": "object",
                "properties": { "file": { "type": "string", "description": "Path relative to the repo root" } },
                "required": ["file"]
            }
        }),
    ]
}

impl CodeIndex {
    /// Answers one of `TOOLS` for the repo that holds `dir`
    pub fn call_tool(&self, dir: &Path, name: &str, args: &serde_json::Value) -> Result<String> {
        let text = |key: &str| {
            args.get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_string)
        };
        let number = |key: &str, default: usize| {
            args.get(key)
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .unwrap_or(default)
        };
        let symbol = || text("symbol").ok_or_else(|| anyhow!("symbol is required"));
        match name {
            "code_map" => {
                let focus: Vec<String> = match args.get("focus_files") {
                    Some(serde_json::Value::Array(files)) => files
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_string)
                        .collect(),
                    Some(serde_json::Value::String(file)) => vec![file.clone()],
                    _ => Vec::new(),
                };
                let query = text("query");
                self.map(
                    dir,
                    &focus,
                    query.as_deref(),
                    number("budget", BUDGET_DEFAULT),
                )
            }
            "code_where" => self.where_is(dir, &symbol()?),
            "code_refs" => self.refs(dir, &symbol()?, number("limit", REFS_DEFAULT)),
            "code_related" => {
                let file = text("file").ok_or_else(|| anyhow!("file is required"))?;
                self.related(dir, &file)
            }
            _ => bail!("{name} is not a code tool"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::path::PathBuf;
    use std::process::Command;
    use std::time::{Duration, Instant};
    use std::{fs, hint};

    use super::*;
    use crate::read::code::tests::{repo, run_git, write};

    /// `src/core.rs` defines `Store` and `open_store`, which `users` files call. `src/rare.rs`
    /// defines `rare_helper`, which only `src/u0.rs` calls, and `src/twin.rs` has its own `open_store`
    fn graph(root: &Path, users: usize) -> PathBuf {
        let repo = repo(root, 0);
        write(
            &repo,
            "src/core.rs",
            "pub struct Store;\n\npub fn open_store() -> Store {\n    Store\n}\n",
        );
        write(&repo, "src/rare.rs", "pub fn rare_helper() {}\n");
        write(&repo, "src/twin.rs", "fn open_store() {}\n");
        for i in 0..users {
            let rare = if i == 0 { "    rare_helper();\n" } else { "" };
            write(
                &repo,
                &format!("src/u{i}.rs"),
                &format!("pub fn user{i}(s: &Store) {{\n    open_store();\n{rare}}}\n"),
            );
        }
        run_git(&repo, &["add", "-A"]);
        run_git(&repo, &["commit", "-q", "-m", "graph"]);
        repo
    }

    #[test]
    fn where_refs_and_related_answer_ranked_rows_that_end_with_the_index_state() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = graph(root.path(), 6);
        let index = CodeIndex::at(&root.path().join("state/code.db"));
        index.index(&repo, Duration::ZERO).expect("index");

        let found = index.where_is(&repo, "open_store").expect("where");
        let rows: Vec<&str> = found.lines().collect();
        assert_eq!(
            rows,
            vec![
                "src/core.rs:3 function pub fn open_store() -> Store {",
                "src/twin.rs:1 function fn open_store() {}",
                "index: complete",
            ],
            "the file the others use comes first"
        );

        let refs = index.refs(&repo, "open_store", 4).expect("refs");
        let rows: Vec<&str> = refs.lines().collect();
        assert_eq!(
            rows[0],
            "6 references to open_store, showing 4, name-based, may include same-name symbols"
        );
        assert_eq!(
            rows[1], "src/u0.rs:2 open_store();",
            "path:line and the line"
        );
        assert_eq!(rows.len(), 6, "4 rows between the header and the state");
        assert_eq!(rows[5], "index: complete");

        let related = index.related(&repo, "src/core.rs").expect("related");
        assert!(
            related.starts_with("src/core.rs uses:\n  none\nused by:\n"),
            "{related}"
        );
        assert!(
            related.contains("  src/u3.rs: open_store, Store\n"),
            "{related}"
        );
        assert!(
            !related.contains("twin"),
            "a same-name file is no neighbour: {related}"
        );
        let related = index
            .related(&repo, &repo.join("src/u0.rs").display().to_string())
            .expect("related by absolute path");
        assert!(
            related.contains("src/core.rs: open_store, Store"),
            "{related}"
        );
        assert!(related.contains("src/rare.rs: rare_helper"), "{related}");
        assert!(
            index.related(&repo, "src/nope.rs").is_err(),
            "an unknown file is an error"
        );
    }

    #[test]
    fn the_map_fits_its_budget_and_ranks_the_used_file_or_the_focus_first() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = graph(root.path(), 10);
        let index = CodeIndex::at(&root.path().join("state/code.db"));
        index.index(&repo, Duration::ZERO).expect("index");

        let map = index.map(&repo, &[], None, BUDGET_MIN).expect("map");
        assert!(
            tokens(&map) <= BUDGET_MIN,
            "{} tokens:\n{map}",
            tokens(&map)
        );
        assert!(map.starts_with("src/core.rs:\n"), "{map}");
        assert!(map.contains("3│pub fn open_store() -> Store {"), "{map}");
        assert!(map.contains("⋮\n"), "gaps are marked: {map}");
        assert!(map.ends_with("index: complete"), "{map}");
        let wide = index.map(&repo, &[], None, 4096).expect("wide map");
        assert!(wide.len() > map.len(), "a bigger budget shows more");
        assert!(wide.contains("src/u9.rs:"), "every file fits: {wide}");

        let focused = index
            .map(&repo, &["src/u0.rs".to_string()], None, 4096)
            .expect("focused map");
        let rare = focused.find("src/rare.rs:").expect("rare in the map");
        let other = focused.find("src/u1.rs:").expect("u1 in the map");
        assert!(
            focused.starts_with("src/u0.rs:\n") && rare < other,
            "the focus file and its callees lead:\n{focused}"
        );

        let asked = index
            .map(&repo, &[], Some("where is rare_helper used"), 4096)
            .expect("map for a query");
        assert!(
            asked.find("src/rare.rs:") < asked.find("src/core.rs:"),
            "a named identifier leads:\n{asked}"
        );
    }

    #[test]
    fn a_query_during_indexing_answers_partial_with_the_focus_and_edited_files() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = graph(root.path(), 3);
        let index = CodeIndex::at(&root.path().join("state/code.db"));
        // The lock stands for a first index that has not committed a batch yet
        let held = index.lock(Duration::ZERO).expect("lock").expect("free");

        let err = index
            .where_is(&repo, "open_store")
            .expect_err("nothing ready");
        assert!(format!("{err:#}").contains("use grep"), "{err:#}");

        let map = index
            .map(&repo, &["src/core.rs".to_string()], None, 1024)
            .expect("map");
        assert!(
            map.contains("src/core.rs:\n"),
            "the focus file is in: {map}"
        );
        assert!(map.ends_with("index: partial 1/7 files"), "{map}");

        write(&repo, "src/u1.rs", "pub fn edited_now() {}\n");
        let found = index.where_is(&repo, "edited_now").expect("where");
        assert!(found.starts_with("src/u1.rs:1 function"), "{found}");
        assert!(found.ends_with("index: partial 1/7 files"), "{found}");
        drop(held);

        let found = index.where_is(&repo, "open_store").expect("where");
        assert!(found.ends_with("index: complete"), "{found}");
    }

    #[test]
    fn a_view_git_cannot_list_answers_stale_from_the_stored_one() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = graph(root.path(), 2);
        let index = CodeIndex::at(&root.path().join("state/code.db"));
        index.index(&repo, Duration::ZERO).expect("index");
        let head = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .expect("rev-parse")
                .stdout,
        )
        .expect("utf-8");

        fs::write(repo.join(".git/index"), "not an index").expect("corrupt");
        let found = index.where_is(&repo, "open_store").expect("where");
        assert!(found.starts_with("src/core.rs:3 function"), "{found}");
        assert!(
            found.ends_with(&format!("index: stale since {}", &head[..12])),
            "{found}"
        );
    }

    #[test]
    fn the_indexer_stores_the_ranking_and_keeps_it_with_its_views() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = graph(root.path(), 2);
        let db = root.path().join("state/code.db");
        let index = CodeIndex::at(&db);
        for round in 0..5 {
            write(&repo, "src/u1.rs", &format!("pub fn round{round}() {{}}\n"));
            run_git(&repo, &["commit", "-q", "-am", "round"]);
            index.index(&repo, Duration::ZERO).expect("index");
        }

        let conn = rusqlite::Connection::open(&db).expect("open");
        let stored: i64 = conn
            .query_row("SELECT count(*) FROM ranks", [], |row| row.get(0))
            .expect("count");
        assert_eq!(stored, 3, "one ranking per kept view");
        let ranks: String = conn
            .query_row(
                "SELECT ranks FROM ranks ORDER BY used_at DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .expect("ranks");
        let ranks: HashMap<String, f64> = serde_json::from_str(&ranks).expect("json");
        assert!(ranks["src/core.rs"] > ranks["src/twin.rs"], "{ranks:?}");
    }

    #[test]
    fn private_items_free_functions_called_through_a_value_and_other_languages_have_no_edge() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = repo(root.path(), 0);
        write(
            &repo,
            "src/lib_a.rs",
            "fn hidden_helper() {}\n\npub fn push() {}\n\npub struct Queue;\n\nimpl Queue {\n    pub fn drain_all(&self) {}\n}\n",
        );
        write(
            &repo,
            "src/user.rs",
            "fn go(v: Vec<u8>, q: Other) {\n    hidden_helper();\n    v.push(1);\n    q.drain_all();\n}\n",
        );
        write(
            &repo,
            "src/typed.rs",
            "fn go(q: &Queue) {\n    q.drain_all();\n}\n",
        );
        write(&repo, "src/path.rs", "fn go() {\n    lib_a::push();\n}\n");
        write(&repo, "web/app.ts", "push();\n");
        run_git(&repo, &["add", "-A"]);
        run_git(&repo, &["commit", "-q", "-m", "edges"]);
        let index = CodeIndex::at(&root.path().join("state/code.db"));
        index.index(&repo, Duration::ZERO).expect("index");

        let related = index.related(&repo, "src/lib_a.rs").expect("related");
        let used_by = related.split("used by:\n").nth(1).expect("used by");
        let names = |file: &str| {
            let line = used_by
                .lines()
                .find(|line| line.trim_start().starts_with(file))
                .unwrap_or_default();
            let mut names: Vec<String> = line
                .split_once(": ")
                .map(|(_, names)| names.split(", ").map(str::to_string).collect())
                .unwrap_or_default();
            names.sort();
            names
        };
        assert_eq!(names("src/typed.rs:"), ["Queue", "drain_all"], "{related}");
        assert_eq!(names("src/path.rs:"), ["lib_a", "push"], "{related}");
        for other in ["src/user.rs", "web/app.ts"] {
            assert!(!used_by.contains(other), "{other} has no edge: {related}");
        }
    }

    #[test]
    fn walked_callers_match_the_sql_join_and_an_edit_shows_in_the_next_view() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = graph(root.path(), 6);
        let index = CodeIndex::at(&root.path().join("state/code.db"));
        index.index(&repo, Duration::ZERO).expect("index");
        let both = |name: &str| {
            let snap = index.snapshot(&repo, &[], Inline::Parse).expect("snapshot");
            let mut joined: Vec<String> = edges(&snap)
                .expect("edges")
                .into_iter()
                .filter(|edge| edge.name == name)
                .map(|edge| edge.from)
                .collect();
            joined.sort();
            joined.dedup();
            let walked = index.file_graph(&snap).expect("graph").callers(name);
            (walked, joined)
        };
        for name in ["open_store", "Store", "rare_helper"] {
            let (walked, joined) = both(name);
            assert!(!joined.is_empty(), "{name} has callers");
            assert_eq!(walked, joined, "callers of {name}");
        }

        write(
            &repo,
            "src/u5.rs",
            "pub fn user5() {\n    rare_helper();\n}\n",
        );
        let (walked, joined) = both("rare_helper");
        assert_eq!(walked, joined, "callers after the edit");
        assert_eq!(walked, ["src/u0.rs", "src/u5.rs"], "the edit is in");
        let (walked, _) = both("open_store");
        assert!(!walked.contains(&"src/u5.rs".to_string()), "{walked:?}");
    }

    /// A repo of `files` Rust files, each defining a function and a type and calling 8 others
    fn generated(root: &Path, files: usize) -> PathBuf {
        let repo = repo(root, 0);
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % u64::try_from(n).expect("fits")).expect("below n")
        };
        for i in 0..files {
            let mut body = format!("pub struct Item{i};\n\npub fn make_item_{i}() -> Item{i} {{\n");
            for _ in 0..8 {
                let j = next(files).min(next(files));
                let _ = writeln!(body, "    make_item_{j}();");
            }
            let _ = writeln!(body, "    Item{i}\n}}");
            write(&repo, &format!("src/m{}/f{i}.rs", i % 40), &body);
        }
        run_git(&repo, &["add", "-A"]);
        run_git(&repo, &["commit", "-q", "-m", "generated"]);
        repo
    }

    /// The time of the first call and the median of the calls after it
    fn timed(calls: usize, mut call: impl FnMut(usize)) -> (Duration, Duration) {
        let mut took: Vec<Duration> = (0..calls)
            .map(|at| {
                let start = Instant::now();
                call(at);
                start.elapsed()
            })
            .collect();
        let first = took.remove(0);
        took.sort_unstable();
        (first, took[took.len() / 2])
    }

    /**
     * `code_related` and the ranking of `code_map` on a generated repo of 3,000 files and on this
     * repo, the first call and the median of the next ones. Each map names other words, so each
     * ranks again. It prints and asserts nothing. Run it with
     * `cargo test --release --lib related_and_map -- --ignored --nocapture`
     **/
    #[test]
    #[ignore = "indexes 3,000 files, run it with --release -- --ignored"]
    fn related_and_map_ranking_times() {
        let root = tempfile::tempdir().expect("tempdir");
        let generated = generated(root.path(), 3000);
        let here = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        for (name, repo, file) in [
            ("generated", generated, "src/m0/f0.rs".to_string()),
            ("brain", here, "src/db.rs".to_string()),
        ] {
            let index = CodeIndex::at(&root.path().join(format!("{name}.db")));
            index.index(&repo, Duration::ZERO).expect("index");
            let files: Vec<String> = index
                .snapshot(&repo, &[], Inline::Parse)
                .expect("snapshot")
                .files()
                .keys()
                .cloned()
                .collect();
            let snap = index.snapshot(&repo, &[], Inline::Parse).expect("snapshot");
            let start = Instant::now();
            let walk = FileGraph::build(&snap).expect("graph");
            let built = start.elapsed();
            let nodes = walk.graph.nodes();
            let (_, median) = timed(1001, |at| {
                let node = u32::try_from(at % nodes).expect("fits");
                hint::black_box(walk.graph.out(node).len() + walk.graph.incoming(node).len());
            });
            eprintln!(
                "{name} graph of {nodes} files: built in {built:?}, a 1-hop walk both ways {median:?}"
            );
            let (first, median) = timed(21, |_| {
                index.snapshot(&repo, &[], Inline::Parse).expect("snapshot");
            });
            eprintln!("{name} snapshot alone: first {first:?}, median {median:?}");
            let (first, median) = timed(21, |at| {
                let file = if at == 0 {
                    &file
                } else {
                    &files[at * 7 % files.len()]
                };
                index.related(&repo, file).expect("related");
            });
            eprintln!("{name} related: first {first:?}, median {median:?}");
            let (first, median) = timed(21, |at| {
                index
                    .map(&repo, &[], Some(&format!("word{at} make_item_{at}")), 1024)
                    .expect("map");
            });
            eprintln!("{name} map: first {first:?}, median {median:?}");
        }
    }

    #[test]
    fn refs_hold_the_text_of_one_file_at_a_time() {
        struct Text<'a>(Vec<u8>, &'a Cell<usize>);
        impl AsRef<[u8]> for Text<'_> {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }
        impl Drop for Text<'_> {
            fn drop(&mut self) {
                self.1.set(self.1.get() - 1);
            }
        }

        let (live, most, loads) = (Cell::new(0), Cell::new(0), Cell::new(0));
        let rows: Vec<(String, u32)> = (0..50)
            .flat_map(|file| (1..=2).map(move |line| (format!("src/f{file}.rs"), line)))
            .collect();
        let found = ref_lines(&rows, |path| {
            live.set(live.get() + 1);
            most.set(most.get().max(live.get()));
            loads.set(loads.get() + 1);
            Some(Text(format!("one {path}\ntwo\n").into_bytes(), &live))
        });
        assert_eq!(found.len(), 100);
        assert_eq!(found[0], ("src/f0.rs", 1, "one src/f0.rs".to_string()));
        assert_eq!(found[1].2, "two");
        assert_eq!(loads.get(), 50);
        assert_eq!(most.get(), 1);
    }

    #[test]
    fn the_first_render_of_a_huge_map_formats_no_more_than_the_budget() {
        let formatted = Cell::new(0);
        let fit = most_that_fit(10_000, 256, |count| {
            formatted.set(formatted.get().max(count));
            count
        });
        assert_eq!(fit, 256);
        assert!(formatted.get() <= 256, "{}", formatted.get());
    }

    #[test]
    fn common_and_private_names_weigh_less_and_long_or_mentioned_ones_more() {
        let none = HashSet::new();
        let spread = Spread {
            definers: 1,
            referrers: 2,
            files: 20,
            untyped: false,
            dotted: true,
        };
        let plain = weight("open", spread, &none);
        assert!(
            weight("open_store", spread, &none) > plain,
            "long snake case"
        );
        assert!(
            weight("OpenStore", spread, &none) > plain,
            "long camel case"
        );
        assert!(weight("_open", spread, &none) < plain, "private");
        let mentioned: HashSet<String> = ["open".to_string()].into();
        assert!(weight("open", spread, &mentioned) > plain, "mentioned");
        let many = Spread {
            definers: 6,
            ..spread
        };
        assert!(weight("open", many, &none) < plain, "defined in many files");
        let everywhere = Spread {
            referrers: 18,
            ..spread
        };
        assert!(
            weight("open", everywhere, &none) < plain,
            "called from most files"
        );
        let untyped = Spread {
            untyped: true,
            ..spread
        };
        assert!(
            weight("open", untyped, &none) < plain,
            "a method of a type never named"
        );
    }
}
