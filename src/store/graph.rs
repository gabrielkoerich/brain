//! A directed graph in compressed rows, held in memory, so a walk of one hop or a ranking reads no SQL

#[cfg(test)]
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use anyhow::Result;
use rusqlite::Connection;

use crate::store::sqlite::Db;

/// One end of an edge as a row holds it: the node at the other end, what joins the two and its weight
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Edge {
    pub(crate) node: u32,
    pub(crate) kind: u32,
    pub(crate) weight: f32,
}

const _: () = assert!(size_of::<Edge>() == 12, "an edge is 12 bytes");

/// Rows replaced since the last build. Past this many the next change builds the rows again
const COMPACT_AT: usize = 1024;

/// The rows of one direction: the edges of node `n` are `edges[start..start + len]` for `spans[n]`
#[derive(Debug)]
struct Rows {
    spans: Vec<(u32, u32)>,
    edges: Arc<[Edge]>,
}

impl Rows {
    /// Rows from `(from, edge)` pairs, each row sorted by node and kind
    fn build(nodes: usize, mut pairs: Vec<(u32, Edge)>) -> Self {
        pairs.sort_by_key(|a| (a.0, a.1.node, a.1.kind));
        let mut spans = vec![(0, 0); nodes];
        for (at, (from, _)) in pairs.iter().enumerate() {
            let span = &mut spans[index(*from)];
            if span.1 == 0 {
                span.0 = id(at);
            }
            span.1 += 1;
        }
        Self {
            spans,
            edges: pairs.into_iter().map(|(_, edge)| edge).collect(),
        }
    }

    fn of(&self, node: u32) -> &[Edge] {
        match self.spans.get(index(node)) {
            Some(&(start, len)) => &self.edges[index(start)..index(start + len)],
            None => &[],
        }
    }
}

fn index(node: u32) -> usize {
    usize::try_from(node).expect("a u32 fits in a usize")
}

fn id(at: usize) -> u32 {
    u32::try_from(at).expect("a graph holds fewer than 2^32 edges")
}

#[derive(Debug)]
struct Base {
    out: Rows,
    into: Rows,
}

impl Base {
    fn build(nodes: usize, pairs: Vec<(u32, Edge)>) -> Self {
        let reversed = pairs
            .iter()
            .map(|(from, edge)| {
                (
                    edge.node,
                    Edge {
                        node: *from,
                        ..*edge
                    },
                )
            })
            .collect();
        Self {
            out: Rows::build(nodes, pairs),
            into: Rows::build(nodes, reversed),
        }
    }
}

/**
 * What a walk reads: the rows of the last build, both ways, and the out rows the writer replaced
 * since then. A clone copies the replaced rows' pointers and never the edges. A reverse walk takes
 * the built row without the edges of replaced nodes, then scans the replaced rows
 **/
#[derive(Clone, Debug)]
pub(crate) struct Graph {
    base: Arc<Base>,
    replaced: HashMap<u32, Arc<[Edge]>>,
    nodes: usize,
}

impl Default for Graph {
    fn default() -> Self {
        Self::new(0, Vec::new())
    }
}

impl Graph {
    /// A graph of `nodes` nodes, numbered from 0, and the edges `(from, edge)`
    pub(crate) fn new(nodes: usize, pairs: Vec<(u32, Edge)>) -> Self {
        let nodes = pairs
            .iter()
            .flat_map(|(from, edge)| [*from, edge.node])
            .map(|node| index(node) + 1)
            .fold(nodes, usize::max);
        Self {
            base: Arc::new(Base::build(nodes, pairs)),
            replaced: HashMap::new(),
            nodes,
        }
    }

    pub(crate) fn nodes(&self) -> usize {
        self.nodes
    }

    /// The edges out of `node`, sorted by node and kind
    pub(crate) fn out(&self, node: u32) -> &[Edge] {
        match self.replaced.get(&node) {
            Some(row) => row,
            None => self.base.out.of(node),
        }
    }

    /// The edges into `node`, each with the node it comes from, sorted by node and kind
    pub(crate) fn incoming(&self, node: u32) -> Vec<Edge> {
        let mut found: Vec<Edge> = self
            .base
            .into
            .of(node)
            .iter()
            .filter(|edge| !self.replaced.contains_key(&edge.node))
            .copied()
            .collect();
        for (from, row) in &self.replaced {
            for edge in row.iter().filter(|edge| edge.node == node) {
                found.push(Edge {
                    node: *from,
                    ..*edge
                });
            }
        }
        found.sort_by_key(|a| (a.node, a.kind));
        found
    }

    /// Every edge as `(from, edge)`, by node
    pub(crate) fn edges(&self) -> impl Iterator<Item = (u32, Edge)> + '_ {
        (0..self.nodes)
            .map(id)
            .flat_map(|from| self.out(from).iter().map(move |edge| (from, *edge)))
    }

    /**
     * A new graph with the edges out of each node of `rows` set to its row. It copies the rows
     * replaced since the last build, and past `COMPACT_AT` of them it builds the rows again
     **/
    pub(crate) fn replace(&self, rows: Vec<(u32, Vec<Edge>)>) -> Self {
        let mut next = Self {
            base: Arc::clone(&self.base),
            replaced: self.replaced.clone(),
            nodes: self.nodes,
        };
        for (node, mut row) in rows {
            row.sort_by_key(|a| (a.node, a.kind));
            next.nodes = row
                .iter()
                .map(|edge| index(edge.node) + 1)
                .fold(next.nodes.max(index(node) + 1), usize::max);
            next.replaced.insert(node, row.into());
        }
        if next.replaced.len() > COMPACT_AT {
            return Self::new(next.nodes, next.edges().collect());
        }

        next
    }

    /**
     * Personalized `PageRank`: each step a node sends `damping` of its rank along its edges in
     * proportion to `weight`, and the rest, with the rank of nodes that send nothing, restarts by
     * `restart`. It stops after `iterations` steps or once the ranks move less than `converged`
     **/
    pub(crate) fn pagerank(
        &self,
        restart: &[f64],
        weight: impl Fn(u32, &Edge) -> f64,
        damping: f64,
        iterations: usize,
        converged: f64,
    ) -> Vec<f64> {
        let n = self.nodes;
        let weights: Vec<Vec<f64>> = (0..n)
            .map(id)
            .map(|from| {
                self.out(from)
                    .iter()
                    .map(|edge| weight(from, edge))
                    .collect()
            })
            .collect();
        let total: Vec<f64> = weights.iter().map(|row| row.iter().sum()).collect();
        let mut ranks = restart.to_vec();
        ranks.resize(n, 0.0);
        for _ in 0..iterations {
            let dangling: f64 = (0..n).filter(|i| total[*i] == 0.0).map(|i| ranks[i]).sum();
            let mut next: Vec<f64> = (0..n)
                .map(|i| {
                    let r = restart.get(i).copied().unwrap_or(0.0);
                    (1.0 - damping) * r + damping * dangling * r
                })
                .collect();
            for (from, row) in weights.iter().enumerate() {
                if total[from] == 0.0 {
                    continue;
                }

                let share = damping * ranks[from] / total[from];
                for (edge, w) in self.out(id(from)).iter().zip(row) {
                    next[index(edge.node)] += share * w;
                }
            }
            let moved: f64 = next.iter().zip(&ranks).map(|(a, b)| (a - b).abs()).sum();
            ranks = next;
            if moved < converged {
                break;
            }
        }
        ranks
    }

    /// Rows replaced since the last build, the test hook for compaction
    #[cfg(test)]
    fn replaced(&self) -> usize {
        self.replaced.len()
    }
}

/// `links.kind` as an edge kind
const LINK: u32 = 0;
const EMBED: u32 = 1;
/// The search's `PageRank` over note links
const DAMPING: f64 = 0.85;
const ITERATIONS: usize = 20;

#[derive(Clone, Debug)]
pub struct Link {
    pub dst: String,
    pub embed: bool,
}

impl Link {
    /// The `links.kind` of the link
    pub fn stored_kind(&self) -> &'static str {
        if self.embed { "embed" } else { "link" }
    }
}

/**
 * The links between notes of both databases. A node is a doc id, times two, plus one in
 * `personal.db`, so `docs.id` is the interned id and a node needs no table of its own. A link to a
 * missing note (`broken:`) has no node, and a doc id past 2^31 has none either
 **/
#[derive(Clone, Debug, Default)]
pub(crate) struct Links {
    graph: Graph,
    /// The `PageRank` of each node over the links of the index, of `personal.db` or of both, each
    /// computed by the first search that needs it, with the highest rank beside it
    ranks: [OnceLock<(Arc<[f64]>, f64)>; 3],
}

#[cfg(test)]
thread_local! {
    static MAXES: Cell<usize> = const { Cell::new(0) };
}

impl PartialEq for Links {
    fn eq(&self, other: &Self) -> bool {
        self.graph.edges().eq(other.graph.edges())
    }
}

pub(crate) fn node(db: Db, id: i64) -> Option<u32> {
    let bit = u32::from(db == Db::Personal);
    u32::try_from(id)
        .ok()
        .filter(|id| (1..1 << 31).contains(id))
        .map(|id| id * 2 + bit)
}

fn doc(node: u32) -> (Db, i64) {
    let db = if node % 2 == 1 {
        Db::Personal
    } else {
        Db::Index
    };
    (db, i64::from(node / 2))
}

fn link_edge(dst: &str, kind: &str) -> Option<Edge> {
    // As `search::parse_id` reads it: a bare id is in the index
    let (db, id) = match dst.split_once(':') {
        Some((db, id)) => (Db::parse_name(db)?, id),
        None => (Db::Index, dst),
    };
    let node = node(db, id.parse().ok()?)?;
    Some(Edge {
        node,
        kind: if kind == "embed" { EMBED } else { LINK },
        weight: 1.0,
    })
}

impl Links {
    pub(crate) fn read(index: &Connection, personal: &Connection) -> Result<Self> {
        let mut pairs = Vec::new();
        for (db, conn) in [(Db::Index, index), (Db::Personal, personal)] {
            let mut stmt = conn.prepare("SELECT src, dst, kind FROM links")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                let (src, dst, kind) = row?;
                if let (Some(from), Some(edge)) = (node(db, src), link_edge(&dst, &kind)) {
                    pairs.push((from, edge));
                }
            }
        }
        Ok(Self {
            graph: Graph::new(0, pairs),
            ranks: Default::default(),
        })
    }

    /// The links of each doc as `conn` holds them now, read back after the commit that changed them
    pub(crate) fn reread(
        &self,
        docs: &[(Db, i64)],
        index: &Connection,
        personal: &Connection,
    ) -> Result<Self> {
        let mut rows = Vec::with_capacity(docs.len());
        for (db, id) in docs {
            let Some(from) = node(*db, *id) else {
                continue;
            };
            let conn = match db {
                Db::Index => index,
                Db::Personal => personal,
            };
            let mut stmt = conn.prepare_cached("SELECT dst, kind FROM links WHERE src = ?1")?;
            let links = stmt
                .query_map([id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let row = links
                .iter()
                .filter_map(|(dst, kind)| link_edge(dst, kind))
                .collect();
            rows.push((from, row));
        }
        if rows.is_empty() {
            return Ok(self.clone());
        }

        Ok(Self {
            graph: self.graph.replace(rows),
            ranks: Default::default(),
        })
    }

    /// The docs that link to `(db, id)`, each with true for an embed, by database and id
    pub(crate) fn backlinks(&self, db: Db, id: i64) -> Vec<(Db, i64, bool)> {
        let Some(at) = node(db, id) else {
            return Vec::new();
        };
        let mut found: Vec<(Db, i64, bool)> = self
            .graph
            .incoming(at)
            .into_iter()
            .map(|edge| {
                let (db, id) = doc(edge.node);
                (db, id, edge.kind == EMBED)
            })
            .collect();
        found.sort_by_key(|(db, id, _)| (*db == Db::Personal, *id));
        found
    }

    /**
     * The `PageRank` of `(db, id)` and the highest of any note, over the links stored in `sources`.
     * It reads like the search's `pagerank`: each distinct link between two notes counts once and a
     * link to itself never, and the walk restarts evenly over the notes with such a link
     **/
    pub(crate) fn rank(&self, db: Db, id: i64, sources: &[Db]) -> (f64, f64) {
        // Bit 0 for the index's links and bit 1 for those of `personal.db`
        let stored =
            u8::from(sources.contains(&Db::Index)) | u8::from(sources.contains(&Db::Personal)) << 1;
        let Some(slot) = usize::from(stored).checked_sub(1).map(|at| &self.ranks[at]) else {
            return (0.0, 0.0);
        };
        let (ranks, max) = if let Some((ranks, max)) = slot.get() {
            (Arc::clone(ranks), *max)
        } else {
            let ranks: Arc<[f64]> = self.pagerank(stored).into();
            #[cfg(test)]
            MAXES.with(|count| count.set(count.get() + 1));
            let max = ranks.iter().copied().fold(0.0, f64::max);
            // A search that computed them beside this one keeps its own, nothing waits
            let _ = slot.set((Arc::clone(&ranks), max));
            (ranks, max)
        };
        let rank = node(db, id)
            .and_then(|at| ranks.get(self::index(at)))
            .copied()
            .unwrap_or(0.0);
        (rank, max)
    }

    /// `sources` as in `rank`: bit 0 counts the index's links, bit 1 those of `personal.db`
    fn pagerank(&self, sources: u8) -> Vec<f64> {
        let stored = |from: u32, edge: &Edge| {
            let bit = if from % 2 == 1 { 2 } else { 1 };
            from != edge.node && sources & bit != 0
        };
        let linked: HashSet<u32> = self
            .graph
            .edges()
            .filter(|(from, edge)| stored(*from, edge))
            .flat_map(|(from, edge)| [from, edge.node])
            .collect();
        if linked.is_empty() {
            return Vec::new();
        }

        let share = 1.0 / f64::from(u32::try_from(linked.len()).unwrap_or(u32::MAX));
        let restart: Vec<f64> = (0..self.graph.nodes())
            .map(|at| if linked.contains(&id(at)) { share } else { 0.0 })
            .collect();
        let weight = |from: u32, edge: &Edge| if stored(from, edge) { 1.0 } else { 0.0 };
        self.graph
            .pagerank(&restart, weight, DAMPING, ITERATIONS, 0.0)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    fn edge(node: u32, kind: u32) -> Edge {
        Edge {
            node,
            kind,
            weight: 1.0,
        }
    }

    fn ends(edges: &[Edge]) -> Vec<(u32, u32)> {
        edges.iter().map(|edge| (edge.node, edge.kind)).collect()
    }

    #[test]
    fn out_and_into_answer_both_ways_and_a_replaced_row_shows_both_ways() {
        let graph = Graph::new(
            4,
            vec![
                (0, edge(1, 7)),
                (0, edge(2, 7)),
                (2, edge(1, 8)),
                (3, edge(1, 7)),
            ],
        );
        assert_eq!(ends(graph.out(0)), [(1, 7), (2, 7)], "out of 0");
        assert_eq!(ends(&graph.incoming(1)), [(0, 7), (2, 8), (3, 7)], "into 1");
        assert!(graph.out(9).is_empty(), "a node past the end has no edges");

        let next = graph.replace(vec![(0, vec![edge(3, 9)])]);
        assert_eq!(
            ends(&next.incoming(1)),
            [(2, 8), (3, 7)],
            "0 no longer links 1"
        );
        assert_eq!(ends(&next.incoming(3)), [(0, 9)], "the new edge, reversed");
        assert_eq!(
            ends(graph.out(0)),
            [(1, 7), (2, 7)],
            "the old snapshot stands"
        );

        let grown = next.replace(vec![(5, vec![edge(6, 1)])]);
        assert_eq!(grown.nodes(), 7, "new nodes extend the graph");
        assert_eq!(ends(&grown.incoming(6)), [(5, 1)], "into a new node");
    }

    #[test]
    fn past_the_bound_a_change_builds_the_rows_again_with_every_change_in() {
        let mut graph = Graph::new(0, Vec::new());
        let mut want = Vec::new();
        for from in 0..=id(COMPACT_AT) {
            graph = graph.replace(vec![(from, vec![edge(from + 1, 0)])]);
            want.push((from, from + 1));
        }
        assert_eq!(graph.replaced(), 0, "compacted");
        let got: Vec<(u32, u32)> = graph.edges().map(|(from, e)| (from, e.node)).collect();
        assert_eq!(got, want, "every edge survives the build");
        assert_eq!(
            ends(&graph.incoming(5)),
            [(4, 0)],
            "and reads back reversed"
        );
    }

    fn links_db(rows: &[&str]) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE links (src INTEGER, dst, kind TEXT)")
            .unwrap();
        for row in rows {
            conn.execute(&format!("INSERT INTO links VALUES (1, {row}, 'link')"), [])
                .unwrap();
        }
        conn
    }

    #[test]
    fn the_highest_rank_is_computed_once_however_many_rows_are_ranked() {
        let index = links_db(&["'index:2'", "'index:3'", "'index:4'"]);
        let personal = links_db(&[]);
        let links = Links::read(&index, &personal).unwrap();
        let sources = [Db::Index];
        let before = MAXES.with(Cell::get);
        let mut max = 0.0;
        for id in 1..=4 {
            max = links.rank(Db::Index, id, &sources).1;
        }
        assert!(max > 0.0, "{max}");
        assert_eq!(MAXES.with(Cell::get) - before, 1);
    }

    #[test]
    fn a_link_row_that_fails_to_read_fails_the_reread() {
        let index = links_db(&["'index:2'", "x'00'"]);
        let personal = links_db(&[]);
        let links = Links::default();
        assert!(links.reread(&[(Db::Index, 1)], &index, &personal).is_err());
    }

    #[test]
    fn pagerank_puts_a_hub_above_its_sources_and_restarts_where_asked() {
        let graph = Graph::new(3, vec![(0, edge(2, 0)), (1, edge(2, 0))]);
        let even = vec![1.0 / 3.0; 3];
        let ranks = graph.pagerank(&even, |_, e| f64::from(e.weight), 0.85, 100, 1e-12);
        assert!(ranks[2] > ranks[0] && ranks[2] > ranks[1], "{ranks:?}");
        let sum: f64 = ranks.iter().sum();
        assert!((sum - 1.0).abs() < 1e-9, "rank is conserved: {sum}");

        let from_0 = graph.pagerank(
            &[1.0, 0.0, 0.0],
            |_, e| f64::from(e.weight),
            0.85,
            100,
            1e-12,
        );
        assert!(from_0[1].abs() < 1e-12, "nothing reaches 1: {from_0:?}");
    }
}
