//! Brute-force int8 KNN over one database's vectors. `knn` is the whole semantic pass, so
//! swapping in a `usearch` index touches this file and nothing else.

/// Pauses for tests: the first thread to reach a key a test set waits there until the test lets
/// go, or for `BLOCKED`
#[cfg(test)]
pub(crate) mod hold;
mod math;
mod slots;
#[cfg(test)]
mod tests;

#[cfg(test)]
use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::Ordering as AtomicOrdering;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::{iter, result};

use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use serde::Serialize;

pub use self::math::{cosine, window_scores};
use self::math::{dot, hamming, norm, push_code, scaled};
use self::slots::{LOADS, snapshot};
pub use self::slots::{Switch, loads, missing, open, put, stamp, store, switch, track};
use crate::ml::embed::quantize;
use crate::store::acl::Access;
use crate::store::filters::{Filters, filter_sql};
use crate::store::sqlite;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Match {
    pub chunk_id: i64,
    pub score: f32,
}

/// The `k` nearest chunks in `path` to `query`, or `None` while that database has no complete
/// vector set. The filters run in SQL, the distances run over the vectors held in memory
pub fn knn(
    path: &Path,
    query: &[i8],
    filters: &Filters,
    access: &Access,
    k: usize,
) -> Result<Option<Vec<Match>>> {
    knn_any(path, &[query], filters, access, k)
}

/// Like `knn`, with each chunk scored by the closest of `queries`, all in one pass over the vectors
pub fn knn_any(
    path: &Path,
    queries: &[&[i8]],
    filters: &Filters,
    access: &Access,
    k: usize,
) -> Result<Option<Vec<Match>>> {
    let Some(snapshot) = snapshot(path)? else {
        return Ok(None);
    };
    let conn = sqlite::reader(path)?;
    knn_any_on(&conn, &snapshot, queries, filters, access, k).map(Some)
}

/// Like `knn`, on a connection the caller already holds
pub fn knn_on(
    conn: &Connection,
    path: &Path,
    query: &[i8],
    filters: &Filters,
    access: &Access,
    k: usize,
) -> Result<Option<Vec<Match>>> {
    let Some(snapshot) = snapshot(path)? else {
        return Ok(None);
    };
    knn_any_on(conn, &snapshot, &[query], filters, access, k).map(Some)
}

fn knn_any_on(
    conn: &Connection,
    snapshot: &Snapshot,
    queries: &[&[i8]],
    filters: &Filters,
    access: &Access,
    k: usize,
) -> Result<Vec<Match>> {
    if narrows(filters, access) {
        let allowed = allowed_chunks(conn, filters, access)?;
        return snapshot.knn(queries, Some(&allowed), k);
    }
    // The status filter and most grants drop few chunks, so the nearest few of all chunks hold the
    // k nearest allowed ones, and listing every allowed id would cost more than the scan
    let wide = k.saturating_mul(OVERFETCH);
    let found = snapshot.knn(queries, None, wide)?;
    let every = found.len() < wide;
    let kept = kept_chunks(conn, found, filters, access)?;
    if kept.len() >= k || every {
        return Ok(kept.into_iter().take(k).collect());
    }
    let allowed = allowed_chunks(conn, filters, access)?;
    snapshot.knn(queries, Some(&allowed), k)
}

/// How many nearest chunks a search reads per hit it needs when it filters after the scan
pub(crate) const OVERFETCH: usize = 4;

/// True when the caller or its grants narrow the search to a part of the index, so its allowed ids
/// are few. A token that sees a small part of the index would get fewer than k hits from the wide pass
pub(crate) fn narrows(filters: &Filters, access: &Access) -> bool {
    access.restricts()
        || filters.scope.is_some()
        || filters.project.is_some()
        || filters.source.is_some()
        || filters.doc_type.is_some()
        || !filters.ops.clauses.is_empty()
}

/// Passes over the vectors on this thread, for the tests that count them
#[cfg(test)]
pub(crate) fn scans() -> u64 {
    SCANS.with(Cell::get)
}

#[cfg(test)]
thread_local! {
    static SCANS: Cell<u64> = const { Cell::new(0) };
}

/// Rows a store needs before a scan prefilters on sign codes. Below it the int8 scan is already
/// fast, and the tests of exact behaviour keep the exact path
const PREFILTER_ROWS: usize = 50_000;

/// Rows the prefilter keeps for each hit asked for, picked by `vector_prefilter_recall`
const OVERSAMPLE: usize = 16;

/// The fewest rows the prefilter keeps, so a small `k` still leaves room for a ranking error
const CANDIDATES_MIN: usize = 2000;

/// int8 vectors of one model, held in memory. `ids`, `data`, `norms` and `codes` share one order.
/// A chunk has one row for each embedder window, so its id repeats on adjacent rows. `codes` holds
/// one sign bit per dimension of each row, packed in 64 bit words, for the prefilter
struct Store {
    model: String,
    dim: usize,
    ids: Vec<i64>,
    data: Vec<i8>,
    norms: Vec<f32>,
    codes: Vec<u64>,
}

impl Store {
    #[cfg(test)]
    fn new(model: String, dim: usize, rows: Vec<(i64, Vec<i8>)>) -> Result<Self> {
        if dim == 0 {
            bail!("model {model} has dim 0");
        }
        let mut store = Self::empty(model, dim);
        store.ids.reserve(rows.len());
        store.data.reserve(rows.len() * dim);
        store.norms.reserve(rows.len());
        store.codes.reserve(rows.len() * store.words());
        for (chunk_id, vector) in rows {
            if vector.is_empty() || vector.len() % dim != 0 {
                bail!(
                    "vector for chunk {chunk_id} has {} dims, model {} has {dim}",
                    vector.len(),
                    store.model
                );
            }
            if store.ids.last().is_some_and(|last| *last >= chunk_id) {
                bail!("chunk {chunk_id} is out of order");
            }
            for window in vector.chunks(dim) {
                store.push(chunk_id, window);
            }
        }
        Ok(store)
    }

    fn empty(model: String, dim: usize) -> Self {
        Self {
            model,
            dim,
            ids: Vec::new(),
            data: Vec::new(),
            norms: Vec::new(),
            codes: Vec::new(),
        }
    }

    /// Fills the flat buffer straight from the rows, so no vector exists twice while it loads
    fn load(conn: &Connection) -> Result<Option<Self>> {
        LOADS.fetch_add(1, AtomicOrdering::Relaxed);
        let Some((model, dim)) = active_model(conn)? else {
            return Ok(None);
        };
        let width = usize::try_from(dim).context("active embedding dim is negative")?;
        if width == 0 {
            bail!("model {model} has dim 0");
        }
        let rows = vector_rows(conn, &model, dim)?;
        let mut store = Self::empty(model.clone(), width);
        store.ids.reserve_exact(rows);
        store.data.reserve_exact(rows * width);
        store.norms.reserve_exact(rows);
        store.codes.reserve_exact(rows * store.words());
        each_vector(conn, &model, dim, |chunk_id, blob| {
            if store.ids.last().is_some_and(|last| *last >= chunk_id) {
                bail!("chunk {chunk_id} is out of order");
            }
            for window in blob.chunks(width) {
                let at = store.data.len();
                store
                    .data
                    .extend(window.iter().map(|byte| byte.cast_signed()));
                store.norms.push(norm(&store.data[at..]));
                push_code(&mut store.codes, &store.data[at..]);
                store.ids.push(chunk_id);
            }
            Ok(())
        })?;
        Ok(Some(store))
    }

    fn len(&self) -> usize {
        self.ids.len()
    }

    /// u64 words in the sign code of one row
    fn words(&self) -> usize {
        self.dim.div_ceil(64)
    }

    fn code(&self, i: usize) -> &[u64] {
        let words = self.words();
        &self.codes[i * words..(i + 1) * words]
    }

    fn contains(&self, chunk_id: i64) -> bool {
        self.ids.binary_search(&chunk_id).is_ok()
    }

    fn row(&self, i: usize) -> &[i8] {
        &self.data[i * self.dim..(i + 1) * self.dim]
    }

    /// The rows of `chunk_id`, one for each of its windows
    fn rows_of(&self, chunk_id: i64) -> Range<usize> {
        self.ids.partition_point(|id| *id < chunk_id)
            ..self.ids.partition_point(|id| *id <= chunk_id)
    }

    /// The chunk's vector as one direction, the mean of its windows, for comparing whole chunks
    fn vector(&self, chunk_id: i64) -> Option<Vec<i8>> {
        let rows = self.rows_of(chunk_id);
        if rows.len() == 1 {
            return Some(self.row(rows.start).to_vec());
        }
        if rows.is_empty() {
            return None;
        }
        let mut sum = vec![0.0; self.dim];
        for i in rows {
            for (total, value) in sum.iter_mut().zip(self.row(i)) {
                *total += f32::from(*value);
            }
        }
        Some(quantize(&sum))
    }

    /// Appends a row whose id is not below any id held
    fn push(&mut self, chunk_id: i64, vector: &[i8]) {
        self.ids.push(chunk_id);
        self.norms.push(norm(vector));
        push_code(&mut self.codes, vector);
        self.data.extend_from_slice(vector);
    }

    /// Replaces every window of `chunk_id` with the windows laid end to end in `vector`
    fn put(&mut self, chunk_id: i64, vector: &[i8]) {
        self.remove(chunk_id);
        let dim = self.dim;
        let at = self.ids.partition_point(|id| *id < chunk_id);
        let windows = vector.len() / dim;
        self.ids.splice(at..at, iter::repeat_n(chunk_id, windows));
        self.norms.splice(at..at, vector.chunks(dim).map(norm));
        let mut codes = Vec::new();
        for window in vector.chunks(dim) {
            push_code(&mut codes, window);
        }
        let words = self.words();
        self.codes.splice(at * words..at * words, codes);
        self.data.splice(at * dim..at * dim, vector.iter().copied());
    }

    fn remove(&mut self, chunk_id: i64) {
        let rows = self.rows_of(chunk_id);
        if !rows.is_empty() {
            self.data.drain(rows.start * self.dim..rows.end * self.dim);
            let words = self.words();
            self.codes.drain(rows.start * words..rows.end * words);
            self.norms.drain(rows.clone());
            self.ids.drain(rows);
        }
    }

    fn check(&self, query: &[i8]) -> Result<()> {
        if query.len() != self.dim {
            bail!(
                "query has {} dims, model {} has {}",
                query.len(),
                self.model,
                self.dim
            );
        }
        Ok(())
    }

    /// `allowed` holds chunk ids in ascending order. `None` scans every vector
    #[cfg(test)]
    fn knn(&self, query: &[i8], allowed: Option<&[i64]>, k: usize) -> Result<Vec<Match>> {
        self.check(query)?;
        let mut best = Vec::with_capacity(k + 1);
        self.scan(&scaled(&[query]), allowed, &[], k, &mut best);
        Ok(best)
    }

    /// Adds the rows closer than the kth in `best`, each scored by its closest query. A store of
    /// `PREFILTER_ROWS` rows or more ranks rows by sign code first and scores only the closest
    fn scan(
        &self,
        queries: &[(&[i8], f32)],
        allowed: Option<&[i64]>,
        hidden: &[i64],
        k: usize,
        best: &mut Vec<Match>,
    ) {
        if self.len() < PREFILTER_ROWS {
            self.scan_exact(queries, allowed, hidden, k, best);
        } else {
            self.scan_two_stage(queries, allowed, hidden, k, best);
        }
    }

    /// Calls `visit` with each row that the ascending `allowed` and `hidden` leave in
    fn eligible(&self, allowed: Option<&[i64]>, hidden: &[i64], mut visit: impl FnMut(usize)) {
        let mut cursor = 0;
        let mut skip = 0;
        for (i, chunk_id) in self.ids.iter().copied().enumerate() {
            if let Some(allowed) = allowed {
                while cursor < allowed.len() && allowed[cursor] < chunk_id {
                    cursor += 1;
                }
                if cursor == allowed.len() {
                    break;
                }
                if allowed[cursor] != chunk_id {
                    continue;
                }
            }
            while skip < hidden.len() && hidden[skip] < chunk_id {
                skip += 1;
            }
            if hidden.get(skip) == Some(&chunk_id) {
                continue;
            }
            if self.norms[i] == 0.0 {
                continue;
            }
            visit(i);
        }
    }

    /// The score of row `i`, from its closest query
    #[expect(
        clippy::as_conversions,
        clippy::cast_precision_loss,
        reason = "a dot product of i8 vectors needs no more than f32 precision for a score"
    )]
    fn score(&self, queries: &[(&[i8], f32)], i: usize) -> f32 {
        let row = self.row(i);
        let row_norm = self.norms[i];
        queries
            .iter()
            .map(|(query, scale)| dot(query, row) as f32 / (scale * row_norm))
            .fold(f32::NEG_INFINITY, f32::max)
    }

    /// Scores every eligible row with the int8 dot product
    fn scan_exact(
        &self,
        queries: &[(&[i8], f32)],
        allowed: Option<&[i64]>,
        hidden: &[i64],
        k: usize,
        best: &mut Vec<Match>,
    ) {
        if k == 0 || queries.is_empty() {
            return;
        }
        self.eligible(allowed, hidden, |i| {
            let score = self.score(queries, i);
            let chunk_id = self.ids[i];
            offer(best, k, Match { chunk_id, score });
        });
    }

    /// Ranks eligible rows by the Hamming distance of their sign code to the closest query's, then
    /// scores the `k * OVERSAMPLE` nearest. Rows tied at the cut all stay, so row order never matters
    fn scan_two_stage(
        &self,
        queries: &[(&[i8], f32)],
        allowed: Option<&[i64]>,
        hidden: &[i64],
        k: usize,
        best: &mut Vec<Match>,
    ) {
        if k == 0 || queries.is_empty() {
            return;
        }
        #[cfg(test)]
        PREFILTERS.with(|count| count.set(count.get() + 1));
        let codes: Vec<Vec<u64>> = queries
            .iter()
            .map(|(query, _)| {
                let mut code = Vec::new();
                push_code(&mut code, query);
                code
            })
            .collect();
        let mut rows = Vec::with_capacity(self.len());
        let mut distances: Vec<u16> = Vec::with_capacity(self.len());
        let mut histogram = vec![0usize; self.words() * 64 + 1];
        self.eligible(allowed, hidden, |i| {
            let row = self.code(i);
            let distance = codes
                .iter()
                .map(|code| hamming(code, row))
                .min()
                .unwrap_or(0);
            histogram[distance] += 1;
            rows.push(i);
            distances.push(u16::try_from(distance).unwrap_or(u16::MAX));
        });
        let want = k.saturating_mul(OVERSAMPLE).max(CANDIDATES_MIN);
        let mut cutoff = histogram.len();
        let mut kept = 0;
        for (distance, count) in histogram.iter().enumerate() {
            kept += count;
            if kept >= want {
                cutoff = distance;
                break;
            }
        }
        for (i, distance) in rows.into_iter().zip(distances) {
            if usize::from(distance) <= cutoff {
                let score = self.score(queries, i);
                let chunk_id = self.ids[i];
                offer(best, k, Match { chunk_id, score });
            }
        }
    }
}

/// Adds `found` to `best`, the `k` closest hits so far, a chunk scoring as its closest window
fn offer(best: &mut Vec<Match>, k: usize, found: Match) {
    // One comparison rejects most candidates before the binary search
    if best.len() == k && closer(&best[k - 1], &found) == Ordering::Less {
        return;
    }
    if let Some(j) = best.iter().position(|kept| kept.chunk_id == found.chunk_id) {
        if closer(&best[j], &found) != Ordering::Greater {
            return;
        }
        best.remove(j);
    }
    let at = best.partition_point(|kept| closer(kept, &found) == Ordering::Less);
    best.insert(at, found);
    best.truncate(k);
}

// Calls to `scan_two_stage` on this thread, for the tests that tell the two paths apart
#[cfg(test)]
thread_local! {
    static PREFILTERS: Cell<u64> = const { Cell::new(0) };
}

/// What a search reads: the vectors of the last load, and the writer's changes since then.
/// `hidden` holds the base ids that a delete removed or that `added` holds a newer vector for
struct Snapshot {
    base: Arc<Store>,
    added: Store,
    hidden: Vec<i64>,
}

impl Snapshot {
    fn new(base: Store) -> Self {
        let added = Store::empty(base.model.clone(), base.dim);
        Self {
            base: Arc::new(base),
            added,
            hidden: Vec::new(),
        }
    }

    fn knn(&self, queries: &[&[i8]], allowed: Option<&[i64]>, k: usize) -> Result<Vec<Match>> {
        for query in queries {
            self.base.check(query)?;
        }
        #[cfg(test)]
        SCANS.with(|scans| scans.set(scans.get() + 1));
        let queries = scaled(queries);
        let mut best = Vec::with_capacity(k + 1);
        self.base
            .scan(&queries, allowed, &self.hidden, k, &mut best);
        self.added.scan(&queries, allowed, &[], k, &mut best);
        Ok(best)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.base.len() - self.hidden.len() + self.added.len()
    }

    fn vector(&self, chunk_id: i64) -> Option<Vec<i8>> {
        if let Some(row) = self.added.vector(chunk_id) {
            return Some(row);
        }
        if self.hidden.binary_search(&chunk_id).is_ok() {
            return None;
        }
        self.base.vector(chunk_id)
    }

    /// The cosine of `query`, with its norm, to each window row of `chunk_id`, in window order
    fn window_scores(&self, query: &[i8], scale: f32, chunk_id: i64) -> Option<Vec<f32>> {
        let store = if self.added.contains(chunk_id) {
            &self.added
        } else if self.hidden.binary_search(&chunk_id).is_ok() {
            return None;
        } else {
            &self.base
        };
        let rows = store.rows_of(chunk_id);
        if rows.is_empty() {
            return None;
        }
        Some(rows.map(|i| store.score(&[(query, scale)], i)).collect())
    }

    fn hide(&mut self, chunk_id: i64) {
        if self.base.contains(chunk_id)
            && let Err(i) = self.hidden.binary_search(&chunk_id)
        {
            self.hidden.insert(i, chunk_id);
        }
    }

    /// A new snapshot with `change` applied. This copies only the changes since the last merge,
    /// and past `MERGE_AT` of them it copies the base once to merge them in
    fn apply(&self, change: &Change) -> Option<Self> {
        #[cfg(test)]
        hold::at(&format!("apply:{}", self.base.model));
        if let Change::Put { model, dim, .. } = change
            && (*model != self.base.model || *dim != self.base.dim)
        {
            return None;
        }
        let mut next = Self {
            base: Arc::clone(&self.base),
            added: Store {
                model: self.added.model.clone(),
                dim: self.added.dim,
                ids: self.added.ids.clone(),
                data: self.added.data.clone(),
                norms: self.added.norms.clone(),
                codes: self.added.codes.clone(),
            },
            hidden: self.hidden.clone(),
        };
        match change {
            Change::Put { dim, rows, .. } => {
                for (chunk_id, vector) in rows {
                    if !vector.is_empty() && vector.len() % *dim == 0 {
                        next.added.put(*chunk_id, vector);
                        next.hide(*chunk_id);
                    }
                }
            }
            Change::Drop(ids) => {
                for chunk_id in ids {
                    next.added.remove(*chunk_id);
                    next.hide(*chunk_id);
                }
            }
        }
        if next.added.len() + next.hidden.len() > MERGE_AT {
            next = Self::new(next.merged());
        }
        Some(next)
    }

    fn merged(&self) -> Store {
        let base = &self.base;
        let mut out = Store::empty(base.model.clone(), base.dim);
        let rows = (base.len() + self.added.len()).saturating_sub(self.hidden.len());
        out.ids.reserve_exact(rows);
        out.norms.reserve_exact(rows);
        out.codes.reserve_exact(rows * base.words());
        out.data.reserve_exact(rows * base.dim);
        let (mut i, mut j) = (0, 0);
        while i < base.len() || j < self.added.len() {
            let from_base = match (base.ids.get(i), self.added.ids.get(j)) {
                (Some(left), Some(right)) => left < right,
                (Some(_), None) => true,
                _ => false,
            };
            if from_base {
                let chunk_id = base.ids[i];
                if self.hidden.binary_search(&chunk_id).is_err() {
                    out.push(chunk_id, base.row(i));
                }
                i += 1;
            } else {
                out.push(self.added.ids[j], self.added.row(j));
                j += 1;
            }
        }
        out
    }
}

/// Changed rows kept beside the base. Each change copies these rows and each merge copies the
/// base, and about the square root of twice the base keeps the sum lowest
const MERGE_AT: usize = 1024;

/// A change the writer committed, applied to the snapshot of the same file
enum Change {
    Put {
        model: String,
        dim: usize,
        rows: Vec<(i64, Vec<i8>)>,
    },
    Drop(Vec<i64>),
}

/// Orders two hits best first: higher score wins, then the lower chunk id, so a tie
/// at the kth place always cuts the same way
fn closer(left: &Match, right: &Match) -> Ordering {
    right
        .score
        .total_cmp(&left.score)
        .then(left.chunk_id.cmp(&right.chunk_id))
}

pub fn chunk_vectors(path: &Path, ids: &[i64]) -> Result<HashMap<i64, Vec<i8>>> {
    let Some(snapshot) = snapshot(path)? else {
        return Ok(HashMap::new());
    };
    let mut out = HashMap::new();
    for id in ids {
        if let Some(row) = snapshot.vector(*id) {
            out.insert(*id, row);
        }
    }
    Ok(out)
}

/// Every allowed chunk id, ascending
pub(crate) fn allowed_chunks(
    conn: &Connection,
    filters: &Filters,
    access: &Access,
) -> Result<Vec<i64>> {
    let (clauses, args) = filter_sql(filters, access);
    // Scanning `chunks` in id order reads every chunk's text, the `chunks_doc_id` index holds the ids
    let sql = format!(
        "SELECT c.id FROM docs d CROSS JOIN chunks c ON c.doc_id = d.id
         WHERE 1 = 1{clauses}"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args), |row| row.get::<_, i64>(0))?;
    let mut ids = rows.collect::<result::Result<Vec<_>, _>>()?;
    ids.sort_unstable();
    Ok(ids)
}

/// The hits of `found` that pass the filters, in the same order
fn kept_chunks(
    conn: &Connection,
    found: Vec<Match>,
    filters: &Filters,
    access: &Access,
) -> Result<Vec<Match>> {
    if found.is_empty() {
        return Ok(found);
    }
    let (clauses, mut args) = filter_sql(filters, access);
    let ids: Vec<i64> = found.iter().map(|hit| hit.chunk_id).collect();
    args.insert(0, serde_json::to_string(&ids)?);
    let sql = format!(
        "SELECT c.id FROM chunks c JOIN docs d ON d.id = c.doc_id
         WHERE c.id IN (SELECT value FROM json_each(?)){clauses}"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args), |row| row.get::<_, i64>(0))?;
    let kept = rows.collect::<result::Result<HashSet<_>, _>>()?;
    Ok(found
        .into_iter()
        .filter(|hit| kept.contains(&hit.chunk_id))
        .collect())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a part that loads after the start is in memory
#[derive(Serialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Load {
    /// Nothing to load: no embedder, or a file with no complete vector set
    #[default]
    Off,
    /// Not in memory yet. The embedder loads on the first embed or query that needs it
    Loading,
    Ready,
}

/// The vectors of a file the search read were not in memory yet
pub const STORE_LOADING: &str = "the vector store is loading";
/// A file the search read has chunks and no complete set. `/health` gives the same reason
pub const NO_VECTOR_SET: &str = "no vector set of the model in use covers every chunk";

pub fn active_model(conn: &Connection) -> Result<Option<(String, i32)>> {
    Ok(conn.query_row(
        "SELECT active_model, active_dim FROM embed_state WHERE id = 1",
        [],
        |row| {
            let model: Option<String> = row.get(0)?;
            let dim: Option<i32> = row.get(1)?;
            Ok(match (model, dim) {
                (Some(model), Some(dim)) => Some((model, dim)),
                _ => None,
            })
        },
    )?)
}

/// Calls `each` with every vector of `model` in chunk order. The blob is borrowed from the row,
/// so the caller copies each vector once, into its own buffer
pub fn each_vector(
    conn: &Connection,
    model: &str,
    dim: i32,
    mut each: impl FnMut(i64, &[u8]) -> Result<()>,
) -> Result<()> {
    let width = usize::try_from(dim).context("active embedding dim is negative")?;
    let mut stmt = conn.prepare(
        "SELECT chunk_id, vec FROM vectors WHERE model = ?1 AND dim = ?2 ORDER BY chunk_id",
    )?;
    let mut rows = stmt.query(rusqlite::params![model, dim])?;
    while let Some(row) = rows.next()? {
        let chunk_id: i64 = row.get(0)?;
        let blob = row.get_ref(1)?.as_blob()?;
        if blob.is_empty() || blob.len() % width != 0 {
            bail!(
                "vector for chunk {chunk_id} has {} bytes, no multiple of dim {dim}",
                blob.len()
            );
        }
        each(chunk_id, blob)?;
    }
    Ok(())
}

pub fn vector_rows(conn: &Connection, model: &str, dim: i32) -> Result<usize> {
    let n: i64 = conn.query_row(
        "SELECT count(*) FROM vectors WHERE model = ?1 AND dim = ?2",
        rusqlite::params![model, dim],
        |row| row.get(0),
    )?;
    Ok(usize::try_from(n).unwrap_or(0))
}
