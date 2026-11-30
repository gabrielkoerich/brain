use std::collections::VecDeque;
use std::result;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};

#[cfg(test)]
use super::QueryVectors;
use super::{Batch, Pending, VECTOR_BATCH, pick};
use crate::ml::device::Device;
use crate::ml::embed::Embedder;
use crate::ml::gpu::{Mode, Probe, Reason};
use crate::store::jobs::{EmbedView, Jobs};
use crate::store::sqlite::Db;
use crate::store::vector::{self, Load};

/// The embed rate on one device and what `/health` last showed
#[derive(Default)]
pub(super) struct Meter {
    device: Option<Device>,
    chunks: usize,
    took: Duration,
    rate: Option<f64>,
    shown: Option<EmbedView>,
}

impl Meter {
    pub(super) fn took(&mut self, device: Device, chunks: usize, took: Duration) {
        if self.device != Some(device) {
            *self = Self {
                device: Some(device),
                shown: self.shown.take(),
                ..Self::default()
            };
        }
        self.chunks += chunks;
        self.took += took;
        if self.chunks >= VECTOR_BATCH {
            let chunks = u32::try_from(self.chunks).unwrap_or(u32::MAX);
            self.rate = Some(f64::from(chunks) / self.took.as_secs_f64().max(1e-6));
            self.chunks = 0;
            self.took = Duration::ZERO;
        }
    }

    /// `backlog` is the chunks in the writer's queues. At zero the rate is of work that ended, so
    /// it is dropped
    pub(super) fn publish(
        &mut self,
        backlog: usize,
        jobs: &Jobs,
        embedder: Option<&dyn Embedder>,
        mode: Mode,
        gpu: Option<&Probe>,
        vram_cap_mb: Option<u64>,
    ) {
        let Some(embedder) = embedder else {
            jobs.set_embedder(Load::Off);
            return;
        };
        jobs.set_embedder(load_of(embedder));
        if backlog == 0 {
            self.rate = None;
            self.chunks = 0;
            self.took = Duration::ZERO;
        }
        let device = embedder.device();
        let view = EmbedView {
            device: device_label(embedder, mode, gpu),
            vram_used_mb: gpu.and_then(Probe::used_mb),
            vram_cap_mb,
            chunks_per_sec: self.rate.filter(|_| self.device == Some(device)),
        };
        if self.shown.as_ref() != Some(&view) {
            jobs.set_embed(view.clone());
            self.shown = Some(view);
        }
    }
}

pub(super) fn load_of(embedder: &dyn Embedder) -> Load {
    if embedder.loaded() {
        Load::Ready
    } else {
        Load::Loading
    }
}

fn device_label(embedder: &dyn Embedder, mode: Mode, gpu: Option<&Probe>) -> String {
    if embedder.device() == Device::Cuda {
        return "cuda".to_string();
    }
    let reason = if embedder.preferred() == Device::Cpu {
        Reason::NoGpu
    } else if mode == Mode::Training {
        gpu.and_then(Probe::reason).unwrap_or(Reason::Error)
    } else {
        Reason::Error
    };
    format!("cpu ({})", reason.as_str())
}

pub(super) fn embed_group(
    embedder: &mut Box<dyn Embedder>,
    group: &[Pending],
    stop: &AtomicBool,
    jobs: &Jobs,
) -> Option<Vec<Vec<i8>>> {
    if stop.load(Ordering::SeqCst) {
        return None;
    }
    let docs: Vec<(String, String)> = group
        .iter()
        .map(|job| (job.title.clone(), job.text.clone()))
        .collect();
    match embedder.embed_titled(&docs) {
        Ok(vectors) if vectors.len() == group.len() => Some(vectors),
        Ok(_) => {
            eprintln!("embed returned the wrong number of vectors");
            jobs.fail("embed", &anyhow::anyhow!("wrong vector count"), None);
            None
        }
        Err(err) => {
            if !stop.load(Ordering::SeqCst) {
                eprintln!("embedding disabled: {err:#}");
                jobs.fail("embed", &err, None);
            }
            None
        }
    }
}

pub(super) fn flush(
    index: &Connection,
    personal: &Connection,
    model: &str,
    dim: i32,
    batch: &Batch,
    jobs: &Jobs,
) -> bool {
    let conn = pick(index, personal, batch.db);
    if let Err(err) = store_vectors(conn, model, dim, &batch.rows) {
        eprintln!("store vector: {err:#}");
        jobs.fail("embed", &err, None);
        return false;
    }
    jobs.ok("embed");
    true
}

pub(super) fn has_vector(conn: &Connection, chunk_id: i64, model: &str, dim: i32) -> bool {
    conn.query_row(
        "SELECT 1 FROM vectors WHERE chunk_id = ?1 AND model = ?2 AND dim = ?3",
        rusqlite::params![chunk_id, model, dim],
        |_| Ok(()),
    )
    .optional()
    .is_ok_and(|found| found.is_some())
}

#[cfg(test)]
pub(super) fn load_query_vectors(conn: &Connection) -> Result<Option<QueryVectors>> {
    let Some((model, dim)) = vector::active_model(conn)? else {
        return Ok(None);
    };
    let mut rows = Vec::new();
    vector::each_vector(conn, &model, dim, |chunk_id, blob| {
        rows.push((chunk_id, unpack_i8(blob)));
        Ok(())
    })?;
    Ok(Some(QueryVectors { model, dim, rows }))
}

/// Chunks the backfill reads at a time, so a model change never holds every chunk's text
const BACKFILL_BATCH: usize = 64;

/// How long the backfill waits after a failed read before it reads the same chunks again
const BACKFILL_RETRY: Duration = Duration::from_secs(5);

/// Chunk ids that miss a vector, and the text of the next few. New notes and the backfill each
/// keep one, so a large ingest never holds every chunk's text
#[derive(Default)]
pub(super) struct ChunkQueue {
    ids: VecDeque<(Db, i64)>,
    staged: VecDeque<Pending>,
    /// Set after a failed read, the chunks it missed stay queued until then
    retry_at: Option<Instant>,
}

impl ChunkQueue {
    /// Queues every chunk in `conn` that has no vector for this model
    pub(super) fn fill_missing(
        &mut self,
        conn: &Connection,
        db: Db,
        model: &str,
        dim: i32,
    ) -> Result<()> {
        let mut stmt = conn.prepare(
            "SELECT c.id FROM chunks c
         WHERE NOT EXISTS (
             SELECT 1 FROM vectors v
             WHERE v.chunk_id = c.id AND v.model = ?1 AND v.dim = ?2
         )
         ORDER BY c.id",
        )?;
        let rows = stmt.query_map(rusqlite::params![model, dim], |row| row.get::<_, i64>(0))?;
        for row in rows {
            self.ids.push_back((db, row?));
        }
        Ok(())
    }

    pub(super) fn add_doc(
        &mut self,
        conn: &Connection,
        db: Db,
        doc_id: i64,
        model: &str,
        dim: i32,
    ) {
        match chunk_jobs(conn, doc_id, model, dim) {
            Ok(ids) => self
                .ids
                .extend(ids.into_iter().map(|chunk_id| (db, chunk_id))),
            Err(err) => eprintln!("queue embed: {err:#}"),
        }
    }

    /// Returns a chunk taken by `next` to the front, so it is the next one again
    pub(super) fn put_back(&mut self, job: Pending) {
        self.staged.push_front(job);
    }

    pub(super) fn is_empty(&self) -> bool {
        self.ids.is_empty() && self.staged.is_empty()
    }

    pub(super) fn len(&self) -> usize {
        self.ids.len() + self.staged.len()
    }

    pub(super) fn clear(&mut self) {
        self.ids.clear();
        self.staged.clear();
        self.retry_at = None;
    }

    /// How long until the queued chunks can be read again after a failure
    pub(super) fn wait(&self) -> Option<Duration> {
        let at = self
            .retry_at
            .filter(|_| self.staged.is_empty() && !self.ids.is_empty())?;
        Some(at.saturating_duration_since(Instant::now()))
    }

    pub(super) fn is_ready(&self) -> bool {
        !self.is_empty() && self.wait().is_none_or(|wait| wait.is_zero())
    }

    /// The next chunk to embed. A chunk deleted since the queue was built is skipped, and a batch
    /// that fails to read goes back on the queue and shows in `/health`
    pub(super) fn next(
        &mut self,
        index: &Connection,
        personal: &Connection,
        jobs: &Jobs,
    ) -> Option<Pending> {
        while self.staged.is_empty() && !self.ids.is_empty() {
            if self.wait().is_some_and(|wait| !wait.is_zero()) {
                return None;
            }

            self.retry_at = None;
            let take = self.ids.len().min(BACKFILL_BATCH);
            let batch: Vec<(Db, i64)> = self.ids.drain(..take).collect();
            let mut missed = Vec::new();
            for db in [Db::Index, Db::Personal] {
                let ids: Vec<i64> = batch
                    .iter()
                    .filter(|(at, _)| *at == db)
                    .map(|(_, id)| *id)
                    .collect();
                if ids.is_empty() {
                    continue;
                }

                match chunk_texts(pick(index, personal, db), &ids) {
                    Ok(rows) => {
                        self.staged
                            .extend(rows.into_iter().map(|(chunk_id, text, title)| Pending {
                                db,
                                chunk_id,
                                text,
                                title,
                            }));
                    }
                    Err(err) => {
                        eprintln!("queue embed: {err:#}");
                        jobs.fail("embed", &err, None);
                        missed.extend(ids.into_iter().map(|id| (db, id)));
                    }
                }
            }
            if !missed.is_empty() {
                for at in missed.into_iter().rev() {
                    self.ids.push_front(at);
                }
                self.retry_at = Some(Instant::now() + BACKFILL_RETRY);
            }
        }
        self.staged.pop_front()
    }
}

/// Each chunk's text, and the title it embeds under: the doc's title, then the chunk's heading
/// when that says more
fn chunk_texts(conn: &Connection, ids: &[i64]) -> Result<Vec<(i64, String, String)>> {
    let marks = vec!["?"; ids.len()].join(",");
    let mut stmt = conn.prepare(&format!(
        "SELECT c.id, c.text, d.title, c.heading FROM chunks c JOIN docs d ON d.id = c.doc_id
         WHERE c.id IN ({marks}) ORDER BY c.id"
    ))?;
    let rows = stmt.query_map(rusqlite::params_from_iter(ids), |row| {
        let title: String = row.get(2)?;
        let heading: Option<String> = row.get(3)?;
        let title = match heading {
            Some(heading) if heading.starts_with(&title) => heading,
            Some(heading) if !heading.is_empty() => format!("{title} / {heading}"),
            _ => title,
        };
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, title))
    })?;
    rows.collect::<result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// The chunks of a doc with no vector from `model`, so a kept chunk never embeds again
fn chunk_jobs(conn: &Connection, doc_id: i64, model: &str, dim: i32) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(
        "SELECT c.id FROM chunks c
         WHERE c.doc_id = ?1 AND NOT EXISTS (
             SELECT 1 FROM vectors v
             WHERE v.chunk_id = c.id AND v.model = ?2 AND v.dim = ?3
         )
         ORDER BY c.ordinal",
    )?;
    let rows = stmt.query_map(rusqlite::params![doc_id, model, dim], |row| {
        row.get::<_, i64>(0)
    })?;
    rows.collect::<result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/**
 * Stores the rows in one transaction, then updates the vectors searches hold in memory to match.
 * A row whose chunk is gone or now holds other text is skipped, because SQLite reuses the rowid of
 * a deleted chunk
 **/
fn store_vectors(
    conn: &Connection,
    model: &str,
    dim: i32,
    rows: &[(i64, String, Vec<i8>)],
) -> Result<()> {
    let width = usize::try_from(dim).context("embedding dim is negative")?;
    let tx = conn.unchecked_transaction()?;
    let mut stored = Vec::with_capacity(rows.len());
    for (id, text, vector) in rows {
        // One vector of `dim` for each embedder window of the chunk, end to end
        if vector.is_empty() || vector.len() % width != 0 {
            eprintln!(
                "skip chunk {id}: vector len {} is no multiple of dim {dim}",
                vector.len()
            );
            continue;
        }
        let current: Option<String> = tx
            .query_row("SELECT text FROM chunks WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()?;
        if current.as_ref() != Some(text) {
            continue;
        }
        tx.execute(
            "INSERT INTO vectors (chunk_id, model, dim, vec) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (chunk_id, model) DO UPDATE SET dim = excluded.dim, vec = excluded.vec",
            rusqlite::params![id, model, dim, pack_i8(vector)],
        )?;
        stored.push((*id, vector.clone()));
    }
    tx.commit()?;
    #[cfg(test)]
    tests::count_store(conn, tests::Store::Commit);
    vector::put(conn, model, width, &stored);
    Ok(())
}

/**
 * Makes `model` the active one once every chunk has its vector, and drops the vectors of other
 * models. The count and the sweep scan every chunk, so the writer runs this only when its queue
 * drains. The flip and the count share one transaction, so a reader never sees a partial set
 **/
pub(super) fn settle(conn: &Connection, model: &str, dim: i32) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    let active: (Option<String>, Option<i32>) = tx.query_row(
        "SELECT active_model, active_dim FROM embed_state WHERE id = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if active.0.as_deref() == Some(model) && active.1 == Some(dim) {
        return Ok(());
    }
    let missing: i64 = tx.query_row(
        "SELECT COUNT(*) FROM chunks c
         WHERE NOT EXISTS (
             SELECT 1 FROM vectors v
             WHERE v.chunk_id = c.id AND v.model = ?1 AND v.dim = ?2
         )",
        rusqlite::params![model, dim],
        |row| row.get(0),
    )?;
    let empty = !tx.query_row("SELECT EXISTS (SELECT 1 FROM chunks)", [], |row| {
        row.get::<_, bool>(0)
    })?;
    if missing > 0 || empty {
        return Ok(());
    }
    tx.execute(
        "UPDATE embed_state SET active_model = ?1, active_dim = ?2 WHERE id = 1",
        rusqlite::params![model, dim],
    )?;
    tx.execute(
        "DELETE FROM vectors WHERE model != ?1 OR dim != ?2",
        rusqlite::params![model, dim],
    )?;
    let switch = vector::switch(&tx);
    tx.commit()?;
    #[cfg(test)]
    tests::count_store(conn, tests::Store::Sweep);
    if let Some(switch) = switch {
        switch.install();
    }
    Ok(())
}

/**
 * A model that is already active never reaches the sweep in `settle`, so rows of a model that was
 * partly backfilled before a switch back would stay. The writer runs this once at start
 **/
pub(super) fn sweep_inactive(conn: &Connection, model: &str, dim: i32) -> Result<()> {
    let active: (Option<String>, Option<i32>) = conn.query_row(
        "SELECT active_model, active_dim FROM embed_state WHERE id = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if active.0.as_deref() != Some(model) || active.1 != Some(dim) {
        return Ok(());
    }
    conn.execute(
        "DELETE FROM vectors WHERE model != ?1 OR dim != ?2",
        rusqlite::params![model, dim],
    )?;
    Ok(())
}

fn pack_i8(values: &[i8]) -> Vec<u8> {
    values.iter().map(|value| value.cast_unsigned()).collect()
}

#[cfg(test)]
pub(super) fn unpack_i8(values: &[u8]) -> Vec<i8> {
    values.iter().map(|value| value.cast_signed()).collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    use std::time::{Duration, Instant};
    use std::{fs, thread};

    use anyhow::{Result, bail};

    use super::*;
    use crate::clock;
    use crate::ml::embed::{
        DEVICE_TOLERANCE, HashEmbedder, MODEL_NAME, int8_within, reference_vector,
    };
    use crate::store::db::tests::{
        Fixture, TEST_DIM, chunk, count, doc, hash_embedder, vector_count, vector_rows,
        wait_for_active, wait_for_vectors,
    };
    use crate::store::db::{Chunk, Doc, Writer, open_write};
    use crate::store::sqlite::open_reader;

    struct Gate {
        left: Mutex<usize>,
        cv: Condvar,
    }

    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                left: Mutex::new(0),
                cv: Condvar::new(),
            })
        }

        fn release(&self, n: usize) {
            *self.left.lock().expect("gate") += n;
            self.cv.notify_all();
        }

        fn wait(&self, stop: &AtomicBool) -> bool {
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut left = self.left.lock().expect("gate");
            loop {
                if stop.load(Ordering::SeqCst) {
                    return false;
                }
                if *left > 0 {
                    *left -= 1;
                    return true;
                }
                if Instant::now() >= deadline {
                    return false;
                }
                let (guard, _) = self
                    .cv
                    .wait_timeout(left, Duration::from_millis(50))
                    .expect("gate");
                left = guard;
            }
        }
    }

    struct Paced {
        model: String,
        gate: Arc<Gate>,
        stop: Arc<AtomicBool>,
    }

    impl Paced {
        fn new(model: &str, gate: Arc<Gate>) -> Self {
            Self {
                model: model.into(),
                gate,
                stop: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    impl Embedder for Paced {
        fn model_name(&self) -> &str {
            &self.model
        }

        fn dim(&self) -> i32 {
            TEST_DIM
        }

        fn bind_stop(&mut self, stop: Arc<AtomicBool>) {
            self.stop = stop;
        }

        fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<i8>>> {
            // One permit per text, so a group of chunks paces like the same chunks one by one
            for _ in texts {
                if !self.gate.wait(&self.stop) {
                    bail!("embedder stopped");
                }
            }
            Ok(texts
                .iter()
                .map(|text| reference_vector(&self.model, text, TEST_DIM, Device::Cpu))
                .collect())
        }
    }

    /// Like the real embedder, not in memory until its first embed
    struct Lazy {
        inner: HashEmbedder,
        loaded: bool,
    }

    impl Embedder for Lazy {
        fn model_name(&self) -> &str {
            self.inner.model_name()
        }

        fn dim(&self) -> i32 {
            self.inner.dim()
        }

        fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<i8>>> {
            self.loaded = true;
            self.inner.embed(texts)
        }

        fn loaded(&self) -> bool {
            self.loaded
        }
    }

    fn wait_for_embedder(writer: &Writer, load: Load) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while writer.jobs().embedder() != load {
            assert!(
                Instant::now() < deadline,
                "the embedder is {:?}",
                writer.jobs().embedder()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// The first searches after a start ranked on keywords while the first query loaded the model
    #[test]
    fn a_warm_start_loads_the_embedder_before_any_search() {
        let fx = Fixture::with_embedder(Some(Box::new(Lazy {
            inner: HashEmbedder::new(MODEL_NAME, TEST_DIM, Device::Cpu),
            loaded: false,
        })));
        // The index is empty, so nothing but a query loads the model
        wait_for_embedder(&fx.writer, Load::Loading);
        assert_eq!(
            fx.writer.jobs().model(),
            Some((MODEL_NAME.to_string(), TEST_DIM))
        );
        fx.writer.warm_embedder().unwrap();
        wait_for_embedder(&fx.writer, Load::Ready);
    }

    #[test]
    fn a_writer_with_no_embedder_shows_it_off() {
        let fx = Fixture::new();
        assert_eq!(fx.writer.jobs().embedder(), Load::Off);
        assert_eq!(fx.writer.jobs().model(), None);
        fx.writer.warm_embedder().unwrap();
    }

    /// The rate stayed at its last value after the queue drained, so an idle brain showed one
    #[test]
    fn the_embed_rate_is_shown_only_while_chunks_wait() {
        let jobs = Jobs::default();
        let embedder = HashEmbedder::new(MODEL_NAME, TEST_DIM, Device::Cpu);
        let mut meter = Meter::default();
        let publish = |meter: &mut Meter, backlog| {
            meter.publish(backlog, &jobs, Some(&embedder), Mode::Free, None, None);
            jobs.embed().expect("published").chunks_per_sec
        };
        meter.took(Device::Cpu, VECTOR_BATCH, Duration::from_secs(4));
        assert_eq!(publish(&mut meter, 100), Some(16.0));
        assert_eq!(publish(&mut meter, 0), None);
        // A later backlog starts a rate of its own
        assert_eq!(publish(&mut meter, 100), None);
    }

    struct Recorder {
        inner: HashEmbedder,
        texts: Arc<Mutex<Vec<String>>>,
    }

    impl Embedder for Recorder {
        fn model_name(&self) -> &str {
            self.inner.model_name()
        }

        fn dim(&self) -> i32 {
            self.inner.dim()
        }

        fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<i8>>> {
            self.texts.lock().expect("texts").extend_from_slice(texts);
            self.inner.embed(texts)
        }
    }

    /// Vector commits and old-model sweeps per database file, for the batching test
    static STORES: Mutex<Vec<(String, u64, u64)>> = Mutex::new(Vec::new());

    #[derive(Clone, Copy)]
    pub(super) enum Store {
        Commit,
        Sweep,
    }

    pub(super) fn count_store(conn: &Connection, store: Store) {
        let path = conn.path().unwrap_or_default().to_string();
        let mut stores = STORES.lock().expect("stores");
        let row = if let Some(at) = stores.iter().position(|row| row.0 == path) {
            &mut stores[at]
        } else {
            stores.push((path, 0, 0));
            stores.last_mut().expect("row")
        };
        match store {
            Store::Sweep => row.2 += 1,
            Store::Commit => row.1 += 1,
        }
    }

    fn store_counts(path: &Path) -> (u64, u64) {
        let path = fs::canonicalize(path).unwrap();
        STORES
            .lock()
            .expect("stores")
            .iter()
            .find(|row| fs::canonicalize(&row.0).ok().as_deref() == Some(path.as_path()))
            .map_or((0, 0), |row| (row.1, row.2))
    }

    #[test]
    fn raw_sessions_are_embedded_like_notes() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("index.db");
        let personal = dir.path().join("personal.db");
        {
            let writer = Writer::spawn_with(&index, &personal, None, None, None).unwrap();
            writer
                .upsert_doc(
                    Db::Index,
                    doc("sessions/claude/a.md"),
                    vec![chunk(0, "alpha")],
                    vec![],
                )
                .unwrap();
        }
        let writer = Writer::spawn_with(
            &index,
            &personal,
            Some(hash_embedder(MODEL_NAME, Device::Cpu)),
            None,
            None,
        )
        .unwrap();
        writer
            .upsert_doc(Db::Index, doc("notes/a.md"), vec![chunk(0, "beta")], vec![])
            .unwrap();
        wait_for_vectors(&index, MODEL_NAME, 2);
        assert_eq!(
            vector_rows(&index, MODEL_NAME)
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        drop(writer);
    }

    fn active_vectors(path: &Path) -> Option<QueryVectors> {
        load_query_vectors(&open_reader(path).unwrap()).unwrap()
    }

    fn vectors_for(model: &str, texts: &[&str]) -> Vec<(i64, Vec<i8>)> {
        texts
            .iter()
            .enumerate()
            .map(|(i, text)| {
                (
                    i64::try_from(i).unwrap() + 1,
                    reference_vector(model, text, TEST_DIM, Device::Cpu),
                )
            })
            .collect()
    }

    #[test]
    fn the_same_text_stays_within_tolerance_on_cpu_and_gpu() {
        let text = "Português and English share this note";
        let cpu = stored_vector(Device::Cpu, text);
        let gpu = stored_vector(Device::Cuda, text);
        assert_eq!(
            cpu,
            reference_vector(MODEL_NAME, text, TEST_DIM, Device::Cpu)
        );
        assert_eq!(
            gpu,
            reference_vector(MODEL_NAME, text, TEST_DIM, Device::Cuda)
        );
        assert!(int8_within(&cpu, &gpu, DEVICE_TOLERANCE));
    }

    fn stored_vector(device: Device, text: &str) -> Vec<i8> {
        let fx = Fixture::with_embedder(Some(hash_embedder(MODEL_NAME, device)));
        fx.writer
            .upsert_doc(Db::Index, doc("notes/a.md"), vec![chunk(0, text)], vec![])
            .unwrap();
        wait_for_active(&fx.index, MODEL_NAME);
        let got = active_vectors(&fx.index).expect("active vectors");
        assert_eq!(got.model, MODEL_NAME);
        assert_eq!(got.dim, TEST_DIM);
        assert_eq!(got.rows.len(), 1);
        got.rows[0].1.clone()
    }

    #[test]
    fn the_backfill_queues_ids_and_reads_text_one_batch_at_a_time() {
        let fx = Fixture::new();
        let chunks = (0..100).map(|i| chunk(i, &format!("text {i}"))).collect();
        fx.writer
            .upsert_doc(Db::Index, doc("notes/a.md"), chunks, vec![])
            .unwrap();
        fx.writer
            .upsert_doc(Db::Personal, doc("me/b.md"), vec![chunk(0, "mine")], vec![])
            .unwrap();
        let index = open_reader(&fx.index).unwrap();
        let personal = open_reader(&fx.personal).unwrap();
        let mut backfill = ChunkQueue::default();
        backfill
            .fill_missing(&index, Db::Index, MODEL_NAME, TEST_DIM)
            .unwrap();
        backfill
            .fill_missing(&personal, Db::Personal, MODEL_NAME, TEST_DIM)
            .unwrap();
        assert_eq!(backfill.ids.len(), 101);

        let jobs = Jobs::default();
        let first = backfill.next(&index, &personal, &jobs).unwrap();
        assert_eq!(first.text, "text 0");
        assert_eq!(backfill.staged.len(), BACKFILL_BATCH - 1);
        let mut texts = vec![first.text];
        while let Some(job) = backfill.next(&index, &personal, &jobs) {
            assert!(backfill.staged.len() < BACKFILL_BATCH);
            texts.push(job.text);
        }
        assert_eq!(texts.len(), 101);
        assert_eq!(texts.last().map(String::as_str), Some("mine"));
        assert!(backfill.is_empty());
    }

    #[test]
    fn a_chunk_is_queued_with_its_docs_title_and_its_heading() {
        let fx = Fixture::new();
        let chunks = vec![
            chunk(0, "no heading here"),
            Chunk {
                heading: Some("Deploy steps".into()),
                ..chunk(1, "under a heading")
            },
            Chunk {
                heading: Some("Title / assistant".into()),
                ..chunk(2, "a heading that starts with the title")
            },
        ];
        let id = fx
            .writer
            .upsert_doc(Db::Index, doc("vault/titled.md"), chunks, vec![])
            .unwrap();
        let index = open_reader(&fx.index).unwrap();
        let personal = open_reader(&fx.personal).unwrap();
        let mut queue = ChunkQueue::default();
        queue.add_doc(&index, Db::Index, id, "another-model", TEST_DIM);
        let jobs = Jobs::default();
        let mut titles = Vec::new();
        while let Some(job) = queue.next(&index, &personal, &jobs) {
            titles.push(job.title);
        }
        assert_eq!(
            titles,
            ["Title", "Title / Deploy steps", "Title / assistant"]
        );
    }

    #[test]
    fn a_large_ingest_queues_chunk_ids_and_no_text() {
        let fx = Fixture::new();
        let body = "word ".repeat(200);
        let chunks = (0..2000)
            .map(|i| chunk(i, &format!("{i} {body}")))
            .collect();
        let id = fx
            .writer
            .upsert_doc(Db::Index, doc("sessions/big.md"), chunks, vec![])
            .unwrap();
        let index = open_reader(&fx.index).unwrap();
        let personal = open_reader(&fx.personal).unwrap();
        let mut fresh = ChunkQueue::default();
        fresh.add_doc(&index, Db::Index, id, MODEL_NAME, TEST_DIM);
        assert_eq!(fresh.ids.len(), 2000);
        assert!(fresh.staged.is_empty(), "the queue holds chunk text");

        let jobs = Jobs::default();
        let first = fresh.next(&index, &personal, &jobs).unwrap();
        assert!(first.text.starts_with("0 word"), "{}", &first.text[..20]);
        assert_eq!(fresh.staged.len(), BACKFILL_BATCH - 1);
    }

    #[test]
    fn a_failed_backfill_read_keeps_its_chunks_and_shows_in_health() {
        let fx = Fixture::new();
        let chunks = (0..3).map(|i| chunk(i, &format!("text {i}"))).collect();
        fx.writer
            .upsert_doc(Db::Index, doc("notes/a.md"), chunks, vec![])
            .unwrap();
        let index = open_reader(&fx.index).unwrap();
        let personal = open_reader(&fx.personal).unwrap();
        let mut backfill = ChunkQueue::default();
        backfill
            .fill_missing(&index, Db::Index, MODEL_NAME, TEST_DIM)
            .unwrap();
        let jobs = Jobs::default();

        // A connection with no chunks table fails the read the way a broken index does
        let broken = Connection::open_in_memory().unwrap();
        assert!(backfill.next(&broken, &personal, &jobs).is_none());
        assert_eq!(
            backfill.ids.len(),
            3,
            "the failed batch went back on the queue"
        );
        assert!(
            !backfill.is_ready(),
            "the backfill waits before it reads again"
        );
        assert!(backfill.wait().is_some_and(|wait| !wait.is_zero()));
        assert!(backfill.next(&index, &personal, &jobs).is_none());
        let (views, degraded) = jobs.snapshot(clock::now_secs());
        assert!(degraded);
        let error = views["embed"].last_error.as_ref().expect("embed error");
        assert_eq!(error.message, "failed");

        backfill.retry_at = Some(Instant::now());
        assert!(backfill.is_ready());
        let mut texts = Vec::new();
        while let Some(job) = backfill.next(&index, &personal, &jobs) {
            texts.push(job.text);
        }
        assert_eq!(texts, ["text 0", "text 1", "text 2"]);
        assert!(backfill.is_empty());
    }

    #[test]
    fn an_edit_replaces_the_stored_vector() {
        let fx = Fixture::with_embedder(Some(hash_embedder("model-a", Device::Cpu)));
        fx.writer
            .upsert_doc(
                Db::Index,
                doc("notes/a.md"),
                vec![chunk(0, "alpha")],
                vec![],
            )
            .unwrap();
        wait_for_active(&fx.index, "model-a");
        assert_eq!(
            active_vectors(&fx.index).unwrap().rows,
            vectors_for("model-a", &["alpha"])
        );

        fx.writer
            .upsert_doc(Db::Index, doc("notes/a.md"), vec![chunk(0, "beta")], vec![])
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        let want = reference_vector("model-a", "beta", TEST_DIM, Device::Cpu);
        loop {
            let got = active_vectors(&fx.index).unwrap();
            if got.rows.len() == 1 && got.rows[0].1 == want {
                assert_eq!(got.model, "model-a");
                assert_eq!(vector_count(&fx.index, "model-a"), 1);
                return;
            }
            assert!(
                Instant::now() < deadline,
                "edit did not replace the stored vector"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn search_ignores_vectors_from_another_model() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("index.db");
        let personal = dir.path().join("personal.db");
        {
            let writer = Writer::spawn_with(
                &index,
                &personal,
                Some(hash_embedder("model-a", Device::Cpu)),
                None,
                None,
            )
            .unwrap();
            writer
                .upsert_doc(
                    Db::Index,
                    doc("notes/a.md"),
                    vec![chunk(0, "alpha"), chunk(1, "beta")],
                    vec![],
                )
                .unwrap();
            writer
                .upsert_doc(
                    Db::Personal,
                    Doc {
                        scope: "personal".into(),
                        ..doc("personal/me.md")
                    },
                    vec![chunk(0, "gamma")],
                    vec![],
                )
                .unwrap();
            wait_for_active(&index, "model-a");
            wait_for_active(&personal, "model-a");
        }
        assert_eq!(
            active_vectors(&index).unwrap().rows,
            vectors_for("model-a", &["alpha", "beta"])
        );
        assert_eq!(
            active_vectors(&personal).unwrap().rows,
            vectors_for("model-a", &["gamma"])
        );

        let gate = Gate::new();
        let _writer = Writer::spawn_with(
            &index,
            &personal,
            Some(Box::new(Paced::new("model-b", Arc::clone(&gate)))),
            None,
            None,
        )
        .unwrap();

        let conn = open_write(&index, Arc::default()).unwrap();
        conn.execute(
            "INSERT INTO vectors (chunk_id, model, dim, vec) VALUES (1, 'other-model', ?1, ?2)",
            rusqlite::params![TEST_DIM, vec![9u8; usize::try_from(TEST_DIM).unwrap()]],
        )
        .unwrap();
        drop(conn);
        assert_eq!(
            active_vectors(&index).unwrap(),
            QueryVectors {
                model: "model-a".into(),
                dim: TEST_DIM,
                rows: vectors_for("model-a", &["alpha", "beta"]),
            }
        );

        // The index batch commits when the writer turns to personal.db, and stays inactive
        // until the whole queue drains
        gate.release(2);
        wait_for_vectors(&index, "model-b", 2);
        let mid = active_vectors(&index).unwrap();
        assert_eq!(mid.model, "model-a");
        assert_eq!(mid.rows, vectors_for("model-a", &["alpha", "beta"]));
        assert_eq!(
            active_vectors(&personal).unwrap().rows,
            vectors_for("model-a", &["gamma"])
        );

        gate.release(1);
        wait_for_active(&index, "model-b");
        wait_for_active(&personal, "model-b");
        assert_eq!(
            active_vectors(&index).unwrap(),
            QueryVectors {
                model: "model-b".into(),
                dim: TEST_DIM,
                rows: vectors_for("model-b", &["alpha", "beta"]),
            }
        );
        assert_eq!(vector_count(&index, "model-a"), 0);
        assert_eq!(vector_count(&index, "other-model"), 0);
        assert_eq!(
            active_vectors(&personal).unwrap().rows,
            vectors_for("model-b", &["gamma"])
        );
    }

    #[test]
    fn a_backfill_commits_vectors_in_batches_and_sweeps_the_old_model_once() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("index.db");
        let personal = dir.path().join("personal.db");
        {
            let writer = Writer::spawn_with(&index, &personal, None, None, None).unwrap();
            for doc_n in 0..10 {
                let chunks = (0..100)
                    .map(|n| chunk(n, &format!("doc {doc_n} chunk {n}")))
                    .collect();
                writer
                    .upsert_doc(Db::Index, doc(&format!("notes/{doc_n}.md")), chunks, vec![])
                    .unwrap();
            }
        }
        let conn = open_write(&index, Arc::default()).unwrap();
        conn.execute(
            "INSERT INTO vectors (chunk_id, model, dim, vec) SELECT id, 'model-a', ?1, ?2 FROM chunks",
            rusqlite::params![TEST_DIM, vec![1u8; usize::try_from(TEST_DIM).unwrap()]],
        )
        .unwrap();
        conn.execute(
            "UPDATE embed_state SET active_model = 'model-a', active_dim = ?1",
            [TEST_DIM],
        )
        .unwrap();
        drop(conn);

        let writer = Writer::spawn_with(
            &index,
            &personal,
            Some(hash_embedder("model-b", Device::Cpu)),
            None,
            None,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while vector_count(&index, "model-a") > 0 {
            assert!(Instant::now() < deadline, "backfill did not finish");
            thread::sleep(Duration::from_millis(20));
        }
        drop(writer);
        assert_eq!(vector_count(&index, "model-b"), 1000);
        assert_eq!(active_vectors(&index).unwrap().model, "model-b");
        let (commits, sweeps) = store_counts(&index);
        assert!(
            commits <= u64::try_from(1000 / VECTOR_BATCH + 2).unwrap(),
            "{commits} commits for 1000 chunks"
        );
        assert_eq!(sweeps, 1);
    }

    #[test]
    fn switching_a_to_b_to_a_leaves_no_vectors_of_b() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("index.db");
        let personal = dir.path().join("personal.db");
        {
            let writer = Writer::spawn_with(&index, &personal, None, None, None).unwrap();
            for doc_n in 0..3 {
                writer
                    .upsert_doc(
                        Db::Index,
                        doc(&format!("notes/{doc_n}.md")),
                        vec![chunk(0, &format!("doc {doc_n}"))],
                        vec![],
                    )
                    .unwrap();
            }
        }
        let conn = open_write(&index, Arc::default()).unwrap();
        let blob = vec![1u8; usize::try_from(TEST_DIM).unwrap()];
        for model in ["model-a", "model-b"] {
            conn.execute(
                "INSERT INTO vectors (chunk_id, model, dim, vec) SELECT id, ?1, ?2, ?3 FROM chunks",
                rusqlite::params![model, TEST_DIM, blob],
            )
            .unwrap();
        }
        conn.execute(
            "UPDATE embed_state SET active_model = 'model-a', active_dim = ?1",
            [TEST_DIM],
        )
        .unwrap();
        drop(conn);

        let writer = Writer::spawn_with(
            &index,
            &personal,
            Some(hash_embedder("model-a", Device::Cpu)),
            None,
            None,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while vector_count(&index, "model-b") > 0 {
            assert!(Instant::now() < deadline, "model-b vectors were not swept");
            thread::sleep(Duration::from_millis(20));
        }
        drop(writer);
        assert_eq!(vector_count(&index, "model-a"), 3);
    }

    #[test]
    fn an_upsert_keeps_the_chunks_whose_text_did_not_change() {
        let fx = Fixture::with_embedder(Some(hash_embedder("model-a", Device::Cpu)));
        let texts: Vec<String> = (0..400)
            .map(|n| format!("turn {n} of the session"))
            .collect();
        let chunks = |texts: &[String]| {
            texts
                .iter()
                .enumerate()
                .map(|(n, text)| chunk(i64::try_from(n).unwrap(), text))
                .collect::<Vec<_>>()
        };
        fx.writer
            .upsert_doc(Db::Index, doc("sessions/a.md"), chunks(&texts), vec![])
            .unwrap();
        wait_for_active(&fx.index, "model-a");
        let before = vector_rows(&fx.index, "model-a");
        assert_eq!(before.len(), 400);

        // A swap of two kept chunks must not trip the unique ordinal
        let mut grown = texts;
        grown.swap(0, 1);
        grown.extend((400..410).map(|n| format!("turn {n} of the session")));
        let embedded = Arc::new(Mutex::new(Vec::new()));
        drop(fx.writer);
        let writer = Writer::spawn_with(
            &fx.index,
            &fx.personal,
            Some(Box::new(Recorder {
                inner: HashEmbedder::new("model-a", TEST_DIM, Device::Cpu),
                texts: Arc::clone(&embedded),
            })),
            None,
            None,
        )
        .unwrap();
        writer
            .upsert_doc(Db::Index, doc("sessions/a.md"), chunks(&grown), vec![])
            .unwrap();
        wait_for_vectors(&fx.index, "model-a", 410);
        drop(writer);
        let mut got = embedded.lock().unwrap().clone();
        got.sort();
        let mut want: Vec<String> = grown[400..].to_vec();
        want.sort();
        assert_eq!(got, want);
        let after = vector_rows(&fx.index, "model-a");
        assert_eq!(&after[..400], &before[..]);
        let conn = open_reader(&fx.index).unwrap();
        let first: String = conn
            .query_row("SELECT text FROM chunks WHERE ordinal = 0", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(first, grown[0]);
        assert_eq!(count(&conn, "chunks"), 410);
    }

    /// Records the size of each embed call and reports `batch` as its group size
    struct Sized {
        inner: HashEmbedder,
        batch: usize,
        calls: Arc<Mutex<Vec<usize>>>,
    }

    impl Embedder for Sized {
        fn model_name(&self) -> &str {
            self.inner.model_name()
        }

        fn dim(&self) -> i32 {
            self.inner.dim()
        }

        fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<i8>>> {
            self.calls.lock().expect("calls").push(texts.len());
            self.inner.embed(texts)
        }

        fn batch_size(&self) -> usize {
            self.batch
        }
    }

    fn embed_call_sizes(batch: usize) -> Vec<usize> {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let embedder: Box<dyn Embedder> = Box::new(Sized {
            inner: HashEmbedder::new("model-a", TEST_DIM, Device::Cpu),
            batch,
            calls: Arc::clone(&calls),
        });
        let fx = Fixture::with_embedder(Some(embedder));
        let chunks: Vec<_> = (0..100)
            .map(|n| chunk(n, &format!("turn {n} of the session")))
            .collect();
        fx.writer
            .upsert_doc(Db::Index, doc("sessions/a.md"), chunks, vec![])
            .unwrap();
        wait_for_vectors(&fx.index, "model-a", 100);
        drop(fx.writer);
        calls.lock().unwrap().clone()
    }

    #[test]
    fn the_writer_groups_chunks_by_the_embedder_batch_size() {
        let sizes = embed_call_sizes(32);
        assert_eq!(sizes.iter().sum::<usize>(), 100);
        assert_eq!(sizes.iter().max(), Some(&32), "{sizes:?}");
        let sizes = embed_call_sizes(8);
        assert_eq!(sizes.iter().max(), Some(&8), "{sizes:?}");
    }

    /// Embeds at once, except `hold`, which waits for the gate and reports that it started
    struct Hold {
        inner: HashEmbedder,
        held: String,
        entered: mpsc::Sender<()>,
        gate: Arc<Gate>,
        stop: Arc<AtomicBool>,
    }

    impl Embedder for Hold {
        fn model_name(&self) -> &str {
            self.inner.model_name()
        }

        fn dim(&self) -> i32 {
            self.inner.dim()
        }

        fn bind_stop(&mut self, stop: Arc<AtomicBool>) {
            self.stop = stop;
        }

        fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<i8>>> {
            if texts.contains(&self.held) {
                let _ = self.entered.send(());
                if !self.gate.wait(&self.stop) {
                    bail!("embedder stopped");
                }
            }
            self.inner.embed(texts)
        }
    }

    #[test]
    fn a_chunk_that_reuses_a_rowid_in_the_open_batch_still_gets_its_vector() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("index.db");
        let personal = dir.path().join("personal.db");
        let first = vec![chunk(0, "first turn"), chunk(1, "last turn, part one")];
        {
            let writer = Writer::spawn_with(&index, &personal, None, None, None).unwrap();
            writer
                .upsert_doc(Db::Index, doc("sessions/a.md"), first.clone(), vec![])
                .unwrap();
        }
        let gate = Gate::new();
        let (entered, started) = mpsc::channel();
        let writer = Arc::new(
            Writer::spawn_with(
                &index,
                &personal,
                Some(Box::new(Hold {
                    inner: HashEmbedder::new("model-a", TEST_DIM, Device::Cpu),
                    held: "last turn, part one".into(),
                    entered,
                    gate: Arc::clone(&gate),
                    stop: Arc::new(AtomicBool::new(false)),
                })),
                None,
                None,
            )
            .unwrap(),
        );
        // Queues both chunks again, so the queue still holds jobs when the held chunk lands
        writer
            .upsert_doc(Db::Index, doc("sessions/a.md"), first, vec![])
            .unwrap();
        started
            .recv_timeout(Duration::from_secs(60))
            .expect("held chunk never embedded");

        // The grown last chunk replaces the held one and takes its rowid
        let push = {
            let writer = Arc::clone(&writer);
            thread::spawn(move || {
                writer.upsert_doc(
                    Db::Index,
                    doc("sessions/a.md"),
                    vec![chunk(0, "first turn"), chunk(1, "last turn, part two")],
                    vec![],
                )
            })
        };
        thread::sleep(Duration::from_millis(200));
        // The backfill and the new note's queue may both have staged the held text, so every hold passes
        gate.release(usize::MAX);
        push.join().unwrap().unwrap();
        wait_for_vectors(&index, "model-a", 2);
        let conn = open_reader(&index).unwrap();
        let text: String = conn
            .query_row(
                "SELECT c.text FROM chunks c JOIN vectors v ON v.chunk_id = c.id
                 WHERE c.ordinal = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(text, "last turn, part two");
    }
}
