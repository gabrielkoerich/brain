use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::Connection;

use super::embed::{ChunkQueue, Meter, embed_group, flush, has_vector, settle, sweep_inactive};
use super::git::{GIT_EVERY, GitState, maybe_commit};
use super::rows::{
    PRUNE_EVERY, delete_doc, delete_token, get_checkpoint, get_key, insert_event, log_query,
    log_use, prune_keys, put_key, put_token, replace_dst, set_checkpoint, set_links, touch_token,
    upsert_doc,
};
use super::{
    ApplyCx, Batch, Command, LoopState, PAUSE_POLL, Pending, RerankJob, VECTOR_BATCH, lock_models,
    pick,
};
use crate::config::Config;
use crate::ml::device::{Device, trim_heap};
use crate::ml::embed::{self, Embedder};
use crate::ml::gpu::{Mode, OnCuda, Probe, Work};
use crate::store::catalog::Keeper;
use crate::store::fts::Tidy;
use crate::store::jobs::Jobs;
use crate::store::offsets::Offsets;
use crate::store::scrub::Scrub;
use crate::store::split::Split;
use crate::store::sqlite::Db;
use crate::text::meta;

/// New notes still embed while training runs, and this pause keeps them out of its way
const TRAINING_PAUSE: Duration = Duration::from_millis(50);

/// A batch older than this commits even when it is not full, so searches see new vectors soon
const VECTOR_FLUSH: Duration = Duration::from_secs(2);
/// How often a writer waiting for a query embed to take the embedder checks for it again
const QUERY_POLL: Duration = Duration::from_millis(2);

/// A drained backlog this large is worth a trim at once
const TRIM_BACKLOG: usize = 1000;
/// Smaller drains trim at most this often
const TRIM_EVERY: Duration = Duration::from_mins(1);

/// glibc locks each arena while it trims, so a trim after every small write would stall readers
struct HeapTrim {
    drained: usize,
    last: Instant,
}

impl HeapTrim {
    fn new() -> Self {
        Self {
            drained: 0,
            last: Instant::now(),
        }
    }

    fn drained(&mut self, chunks: usize) {
        self.drained += chunks;
    }

    /// Trims when the queue is empty and a real backlog drained, or a minute passed since the last
    fn settled(&mut self) {
        let due =
            self.drained > TRIM_BACKLOG || (self.drained > 0 && self.last.elapsed() >= TRIM_EVERY);
        if due {
            trim_heap();
            self.drained = 0;
            self.last = Instant::now();
        }
    }
}

/// Borrowed loop state for one command
struct DispatchCx<'a> {
    index: &'a Connection,
    personal: &'a Connection,
    config: Option<&'a Config>,
    /// The model and dim new chunks embed with, `None` without an embedder
    model: Option<(&'a str, i32)>,
    queue: &'a mut ChunkQueue,
    keeper: &'a mut Keeper,
    git: &'a mut Option<GitState>,
    jobs: &'a Jobs,
}

pub(super) fn writer_loop(state: LoopState) {
    let LoopState {
        index,
        personal,
        mut keeper,
        rx,
        models,
        waiting,
        rerank_tx,
        rerank_cuda,
        training,
        reranked,
        stop,
        closing,
        config,
        jobs,
        commands,
    } = state;
    let mut scrub = Scrub::new(Arc::clone(&jobs));
    let mut split = Split::new(Arc::clone(&jobs), &index, &personal);
    let mut tidy = Tidy::new(Arc::clone(&jobs));
    let mut offsets = Offsets::new(Arc::clone(&jobs), config.as_ref(), &index, &personal);
    let mut git = config.as_ref().map(|config| GitState {
        vault: config.vault.clone(),
        dirty: false,
        last: Instant::now(),
        jobs: Arc::clone(&jobs),
    });
    let (model, dim) = {
        let mut held = lock_models(&models);
        let on_gpu = held
            .embedder
            .as_ref()
            .map_or(rerank_tx.is_some(), |embedder| {
                embedder.preferred() == Device::Cuda
            });
        if let Some(gpu) = held.gpu.as_mut().filter(|_| on_gpu) {
            gpu.hold();
        }
        let embedder = held.embedder.as_ref();
        (
            embedder.map(|embedder| embedder.model_name().to_string()),
            embedder.map_or(0, |embedder| embedder.dim()),
        )
    };
    // New notes embed in either mode. The backfill waits while training runs
    let mut fresh = ChunkQueue::default();
    let mut backfill = ChunkQueue::default();
    let mut meter = Meter::default();
    let vram_cap = config.as_ref().map(|config| config.gpu.vram_mb);
    let mut batch: Option<Batch> = None;
    let mut pruned = Instant::now();
    // A commit since the last check, or the start, may have completed a model
    let mut unsettled = true;
    let mut trim = HeapTrim::new();
    // What the writer saw of the models on its last turn that did not leave them to a query embed
    let mut mode = Mode::Free;
    let mut has_embedder = model.is_some();
    let mut polls_gpu = false;
    // Chunks per embedder call, 8 on the CPU. The embedder buckets them by length and a query embed waits for one group
    let mut group_max = embed::CPU_BATCH;
    if let Some(model) = &model {
        for conn in [&index, &personal] {
            if let Err(err) = sweep_inactive(conn, model, dim) {
                eprintln!("sweep vectors: {err:#}");
                jobs.fail("embed", &err, None);
            }
        }
        if let Err(err) = backfill.fill_missing(&index, Db::Index, model, dim) {
            eprintln!("queue embed: {err:#}");
            jobs.fail("embed", &err, None);
        }
        if let Err(err) = backfill.fill_missing(&personal, Db::Personal, model, dim) {
            eprintln!("queue embed: {err:#}");
            jobs.fail("embed", &err, None);
        }
    }
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        maybe_commit(&mut git);
        if pruned.elapsed() >= PRUNE_EVERY {
            pruned = Instant::now();
            for conn in [&index, &personal] {
                if let Err(err) = prune_keys(conn) {
                    eprintln!("prune keys: {err:#}");
                }
            }
        }
        scrub.poll(&index, &personal, &closing);
        split.poll(&index, &personal, &closing);
        offsets.poll(&index, &personal, config.as_ref(), &closing);
        // A query embed takes the models ahead of the next chunk group, and commands still run meanwhile
        let querying = waiting.load(Ordering::SeqCst) > 0;
        if !querying {
            let mut held = lock_models(&models);
            let held = &mut *held;
            has_embedder = held.embedder.is_some();
            let has_models = has_embedder || rerank_tx.is_some();
            polls_gpu = held.gpu.is_some() && has_models;
            let embeds = has_embedder && !(fresh.is_empty() && backfill.is_empty());
            let reranks = reranked.swap(false, Ordering::SeqCst);
            let work = if embeds || reranks {
                Work::Waits
            } else {
                Work::Idle
            };
            mode = apply_mode(
                held.gpu.as_mut().filter(|_| has_models),
                work,
                held.embedder.as_mut(),
                rerank_tx.as_ref(),
                &rerank_cuda,
                &mut held.rerank_mode,
            );
            training.store(mode == Mode::Training, Ordering::SeqCst);
            group_max = held
                .embedder
                .as_ref()
                .map_or(embed::CPU_BATCH, |embedder| embedder.batch_size());
            meter.publish(
                fresh.len() + backfill.len(),
                &jobs,
                held.embedder.as_deref(),
                mode,
                held.gpu.as_ref(),
                vram_cap,
            );
        }
        let ready = !querying
            && has_embedder
            && (fresh.is_ready() || (mode == Mode::Free && backfill.is_ready()));
        if !ready && let Some(model) = model.as_deref() {
            if let Some(batch) = batch.take() {
                flush(&index, &personal, model, dim, &batch, &jobs);
                unsettled = true;
            }
            if unsettled && fresh.is_empty() && backfill.is_empty() {
                for conn in [&index, &personal] {
                    if let Err(err) = settle(conn, model, dim) {
                        eprintln!("settle vectors: {err:#}");
                        jobs.fail("embed", &err, None);
                    }
                }
                unsettled = false;
                trim.settled();
                tidy.arm(&index, &personal);
            }
        }
        if !ready {
            tidy.poll(&index, &personal, &closing);
        }
        // A backfill that waits to retry a failed read wakes the loop when the wait ends
        let retry = [fresh.wait(), backfill.wait().filter(|_| mode == Mode::Free)]
            .into_iter()
            .flatten()
            .min()
            .filter(|_| has_embedder);
        let command = if querying {
            // A closed queue leaves the backlog to the turn after the query embed, as on a normal stop
            rx.recv_timeout(QUERY_POLL).ok()
        } else if ready {
            match rx.try_recv() {
                Ok(command) => Some(command),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    // A stopping server leaves the backlog for the next start, like a pause
                    if stop.load(Ordering::SeqCst) || closing.load(Ordering::SeqCst) {
                        break;
                    }
                    None
                }
            }
        } else if polls_gpu {
            // Poll while idle so a training job can unload the GPU, and sooner when the scrub has a step
            let wait = [scrub.wait(), split.wait(), offsets.wait(), tidy.wait()]
                .into_iter()
                .flatten()
                .min()
                .map_or(PAUSE_POLL, |wait| wait.min(PAUSE_POLL));
            match rx.recv_timeout(wait.max(Duration::from_millis(1))) {
                Ok(command) => Some(command),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                // Drop during a pause leaves backfill for the next start
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            let git_wait = git
                .as_ref()
                .filter(|git| git.dirty)
                .map(|git| GIT_EVERY.saturating_sub(git.last.elapsed()));
            let wait = [
                git_wait,
                scrub.wait(),
                split.wait(),
                offsets.wait(),
                tidy.wait(),
                retry,
            ]
            .into_iter()
            .flatten()
            .min();
            match wait {
                Some(wait) => match rx.recv_timeout(wait.max(Duration::from_millis(1))) {
                    Ok(command) => Some(command),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                },
                None => match rx.recv() {
                    Ok(command) => Some(command),
                    Err(_) => break,
                },
            }
        };
        if let Some(command) = command {
            commands.fetch_add(1, Ordering::SeqCst);
            if let Command::Scrub = command {
                scrub.start(&index, &personal);
                continue;
            }
            if let Command::Optimize = command {
                tidy.arm_all(&index, &personal);
                continue;
            }
            if matches!(command, Command::Upsert(_) | Command::Delete { .. }) {
                tidy.arm(&index, &personal);
            }

            let queue_model = model
                .as_deref()
                .filter(|_| has_embedder)
                .map(|model| (model, dim));
            dispatch(
                DispatchCx {
                    index: &index,
                    personal: &personal,
                    config: config.as_ref(),
                    model: queue_model,
                    queue: &mut fresh,
                    keeper: &mut keeper,
                    git: &mut git,
                    jobs: &jobs,
                },
                command,
            );
            keeper.refresh(&index, &personal);
            continue;
        }
        if !ready {
            continue;
        }
        let Some(model) = model.as_deref() else {
            fresh.clear();
            backfill.clear();
            continue;
        };
        let mut group: Vec<Pending> = Vec::new();
        while group.len() < group_max {
            let (next, from_fresh) = match fresh.next(&index, &personal, &jobs) {
                Some(job) => (Some(job), true),
                None if mode == Mode::Free => (backfill.next(&index, &personal, &jobs), false),
                None => (None, false),
            };
            let Some(job) = next else {
                break;
            };
            // A group is one database, so one commit covers it
            if group.first().is_some_and(|first| first.db != job.db) {
                if from_fresh {
                    fresh.put_back(job);
                } else {
                    backfill.put_back(job);
                }
                break;
            }
            // A deleted chunk's rowid comes back with new text, so the text must match too
            let done = batch.as_ref().is_some_and(|batch| {
                batch.db == job.db
                    && batch
                        .rows
                        .iter()
                        .any(|row| row.0 == job.chunk_id && row.1 == job.text)
            }) || group
                .iter()
                .any(|seen| seen.chunk_id == job.chunk_id && seen.text == job.text);
            if done || has_vector(pick(&index, &personal, job.db), job.chunk_id, model, dim) {
                continue;
            }
            group.push(job);
        }
        let Some(db) = group.first().map(|job| job.db) else {
            continue;
        };
        if batch.as_ref().is_some_and(|batch| batch.db != db)
            && let Some(batch) = batch.take()
        {
            flush(&index, &personal, model, dim, &batch, &jobs);
            unsettled = true;
        }
        let mut held = lock_models(&models);
        let embedded = held.embedder.as_mut().and_then(|embedder| {
            let device = embedder.device();
            let started = Instant::now();
            let vectors = embed_group(embedder, &group, &stop, &jobs);
            meter.took(device, group.len(), started.elapsed());
            vectors
        });
        let Some(vectors) = embedded else {
            held.embedder = None;
            drop(held);
            has_embedder = false;
            if let Some(batch) = batch.take() {
                flush(&index, &personal, model, dim, &batch, &jobs);
            }
            fresh.clear();
            backfill.clear();
            continue;
        };
        drop(held);
        trim.drained(vectors.len());
        let open = batch.get_or_insert_with(|| Batch {
            db,
            rows: Vec::new(),
            started: Instant::now(),
        });
        for (job, vector) in group.into_iter().zip(vectors) {
            open.rows.push((job.chunk_id, job.text, vector));
        }
        // An empty queue commits on the next turn, before the writer waits
        if (open.rows.len() >= VECTOR_BATCH || open.started.elapsed() >= VECTOR_FLUSH)
            && let Some(batch) = batch.take()
        {
            unsettled = true;
            if !flush(&index, &personal, model, dim, &batch, &jobs) {
                lock_models(&models).embedder = None;
                has_embedder = false;
                fresh.clear();
                backfill.clear();
            }
        }
        if mode == Mode::Training {
            thread::sleep(TRAINING_PAUSE);
        }
    }
    if let (Some(batch), Some(model)) = (batch.take(), model.as_deref()) {
        flush(&index, &personal, model, dim, &batch, &jobs);
    }
}

/// Checks the GPU and moves both models to match, before each chunk, query embed and rerank
pub(super) fn apply_mode(
    gpu: Option<&mut Probe>,
    work: Work,
    embedder: Option<&mut Box<dyn Embedder>>,
    rerank_tx: Option<&mpsc::Sender<RerankJob>>,
    rerank_cuda: &AtomicBool,
    rerank_mode: &mut Option<Mode>,
) -> Mode {
    let mut gpu = gpu;
    // What is loaded now decides the mode, so held is set before the probe reads it
    let rerank_loaded = rerank_cuda.load(Ordering::SeqCst);
    let embed_loaded = embedder
        .as_deref()
        .is_some_and(|embedder| embedder.loaded_on_cuda());
    if let Some(gpu) = gpu.as_deref_mut() {
        if rerank_loaded || embed_loaded {
            gpu.loaded(OnCuda {
                embed: embed_loaded,
                rerank: rerank_loaded,
            });
        } else {
            gpu.unloaded();
        }
    }
    let mode = gpu.map_or(Mode::Free, |gpu| gpu.mode_for(work));
    if let Some(embedder) = embedder {
        embedder.set_mode(mode);
    }
    if *rerank_mode != Some(mode)
        && let Some(tx) = rerank_tx
    {
        let _ = tx.send(RerankJob::SetMode(mode));
        *rerank_mode = Some(mode);
    }
    mode
}

fn dispatch(cx: DispatchCx<'_>, cmd: Command) {
    let DispatchCx {
        index,
        personal,
        config,
        model,
        queue,
        keeper,
        git,
        jobs,
    } = cx;
    match cmd {
        Command::Upsert(cmd) => {
            let conn = pick(index, personal, cmd.db);
            let result = upsert_doc(conn, &cmd);
            // The catalog takes the change before the reply, so a page the caller opens next sees it
            keeper.refresh(index, personal);
            if let Ok(id) = result {
                if let Some((model, dim)) = model {
                    queue.add_doc(conn, cmd.db, id, model, dim);
                }
                let _ = cmd.reply.send(Ok(id));
            } else {
                let _ = cmd.reply.send(result);
            }
        }
        Command::Delete { db, path, reply } => {
            let conn = pick(index, personal, db);
            let result = delete_doc(conn, &path);
            keeper.refresh(index, personal);
            let _ = reply.send(result);
        }
        Command::SetLinks {
            db,
            src,
            links,
            reply,
        } => {
            let conn = pick(index, personal, db);
            let result = set_links(conn, src, &links);
            keeper.refresh(index, personal);
            let _ = reply.send(result);
        }
        Command::SetMeta {
            db,
            doc_id,
            meta,
            reply,
        } => {
            let conn = pick(index, personal, db);
            let result = conn
                .unchecked_transaction()
                .and_then(|tx| meta::store(&tx, doc_id, &meta).and_then(|()| tx.commit()))
                .map_err(Into::into);
            keeper.refresh(index, personal);
            let _ = reply.send(result);
        }
        Command::ReplaceDst { from, to, reply } => {
            let result = replace_dst(index, personal, &from, &to);
            keeper.refresh(index, personal);
            let _ = reply.send(result);
        }
        Command::LogQuery {
            query,
            args,
            hit_count,
            reply,
        } => {
            let _ = reply.send(log_query(index, &query, &args, hit_count));
        }
        Command::LogEvent {
            db,
            kind,
            payload,
            reply,
        } => {
            let conn = pick(index, personal, db);
            let result = insert_event(conn, &kind, &payload);
            if let Err(err) = &result {
                eprintln!("log event {kind}: {err:#}");
            }
            let _ = reply.send(result);
        }
        Command::PutToken {
            client,
            hash,
            expires,
            reply,
        } => {
            let _ = reply.send(put_token(index, &client, &hash, expires.as_deref()));
        }
        Command::DeleteToken { client, reply } => {
            let _ = reply.send(delete_token(index, &client));
        }
        Command::TouchToken { hash, reply } => {
            let result = touch_token(index, &hash);
            if let Err(err) = &result {
                eprintln!("token last used: {err:#}");
            }
            let _ = reply.send(result);
        }
        Command::GetCheckpoint {
            source,
            external_id,
            reply,
        } => {
            let _ = reply.send(get_checkpoint(index, &source, &external_id));
        }
        Command::SetCheckpoint {
            source,
            external_id,
            hash,
            mtime,
            reply,
        } => {
            let result = set_checkpoint(index, &source, &external_id, &hash, mtime);
            if let Err(err) = &result {
                eprintln!("checkpoint {source} {external_id}: {err:#}");
            }
            let _ = reply.send(result);
        }
        Command::GetKey { key, reply } => {
            let _ = reply.send(get_key(index, &key));
        }
        Command::PutKey {
            key,
            kind,
            result,
            reply,
        } => {
            let _ = reply.send(put_key(index, &key, &kind, &result));
        }
        Command::Apply { job, reply } => {
            let cx = ApplyCx {
                index,
                personal,
                config,
            };
            let out = job.apply(&cx);
            keeper.refresh(index, personal);
            if out.result.is_ok()
                && out.changed
                && let Some(git) = git.as_mut()
            {
                git.dirty = true;
                jobs.mark_dirty();
            }
            // A refused write can still have indexed the hand edit it was refused for
            if let Some((model, dim)) = model {
                for (db, id) in out.embeds {
                    queue.add_doc(pick(index, personal, db), db, id, model, dim);
                }
            }
            let _ = reply.send(out.result);
        }
        Command::Scrub | Command::Optimize | Command::Stop => {}
        Command::FlushGit { reply } => {
            let result = if let Some(git) = git.as_mut() {
                git.commit()
            } else {
                Ok(())
            };
            let _ = reply.send(result);
        }
        Command::LogUse { path, kind, reply } => {
            let _ = reply.send(log_use(index, &path, &kind));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs::{self, File};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    use anyhow::Result;

    use super::*;
    use crate::config::Gpu;
    use crate::ml::embed::{HashEmbedder, MODEL_NAME, reference_vector};
    use crate::ml::gpu::fake::Fake;
    use crate::ml::gpu::{CALL_TIMEOUT, CONTEXT_MB, QUIET};
    use crate::ml::rerank::{self, ModelReranker, Reranker};
    use crate::store::db::tests::{
        TEST_DIM, chunk, doc, hash_embedder, vector_count, vector_rows, wait_for_active,
        wait_for_vectors,
    };
    use crate::store::db::{QueryVector, Writer};
    use crate::store::jobs::EmbedView;
    use crate::testing::{BLOCKED, NO_WAIT, TRIMS};

    struct ModeLog {
        inner: HashEmbedder,
        modes: Arc<Mutex<Vec<Mode>>>,
    }

    impl Embedder for ModeLog {
        fn model_name(&self) -> &str {
            self.inner.model_name()
        }

        fn dim(&self) -> i32 {
            self.inner.dim()
        }

        fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<i8>>> {
            self.inner.embed(texts)
        }

        fn set_mode(&mut self, mode: Mode) {
            self.modes.lock().expect("modes").push(mode);
            self.inner.set_mode(mode);
        }

        fn device(&self) -> Device {
            self.inner.device()
        }

        fn preferred(&self) -> Device {
            self.inner.preferred()
        }
    }

    #[test]
    fn an_idle_writer_runs_nvidia_smi_at_most_once_over_ten_turns() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("index.db");
        let fake = Fake::new(dir.path(), 5412);
        let calls = dir.path().join("calls");
        fake.counted(5412, &calls);
        let count = || {
            fs::read_to_string(&calls)
                .unwrap_or_default()
                .lines()
                .count()
        };
        // A zero busy interval checks on every turn, so only the idle interval keeps the count down
        let writer = Writer::spawn_with(
            &index,
            &dir.path().join("personal.db"),
            Some(hash_embedder(MODEL_NAME, Device::Cuda)),
            None,
            Some(fake.probe(Duration::ZERO)),
        )
        .unwrap();
        wait_for_device(&writer, "cuda");
        thread::sleep(PAUSE_POLL * 10);
        assert!(count() <= 1, "{} calls", count());

        // Work wakes the checks again
        writer
            .upsert_doc(
                Db::Index,
                doc("notes/a.md"),
                vec![chunk(0, "alpha")],
                vec![],
            )
            .unwrap();
        wait_for_vectors(&index, MODEL_NAME, 1);
        assert!(count() >= 2, "{} calls", count());
    }

    #[test]
    fn training_pauses_the_backfill_and_embeds_new_notes_on_the_cpu() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("index.db");
        let personal = dir.path().join("personal.db");
        {
            let writer = Writer::spawn_with(&index, &personal, None, None, None).unwrap();
            writer
                .upsert_doc(
                    Db::Index,
                    doc("notes/a.md"),
                    vec![chunk(0, "alpha")],
                    vec![],
                )
                .unwrap();
        }
        assert_eq!(vector_count(&index, MODEL_NAME), 0);

        let fake = Fake::new(dir.path(), 5412);
        let lock = dir.path().join("ml.lock");
        fs::write(&lock, "").unwrap();
        let job = File::open(&lock).unwrap();
        job.lock().unwrap();
        let modes = Arc::new(Mutex::new(Vec::new()));
        let writer = Writer::spawn_with(
            &index,
            &personal,
            Some(Box::new(ModeLog {
                inner: HashEmbedder::new(MODEL_NAME, TEST_DIM, Device::Cuda),
                modes: Arc::clone(&modes),
            })),
            None,
            Some(
                fake.probe(Duration::ZERO)
                    .with_yield_lock(&lock, Duration::ZERO),
            ),
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if modes.lock().expect("modes").contains(&Mode::Training) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "writer did not unload for the training job"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(vector_count(&index, MODEL_NAME), 0);

        // The queued alpha chunk waits, and the new note embeds on the CPU
        writer
            .upsert_doc(Db::Index, doc("notes/b.md"), vec![chunk(0, "beta")], vec![])
            .unwrap();
        wait_for_vectors(&index, MODEL_NAME, 1);
        assert_eq!(
            vector_rows(&index, MODEL_NAME),
            vec![(
                2,
                reference_vector(MODEL_NAME, "beta", TEST_DIM, Device::Cpu)
            )]
        );

        job.unlock().unwrap();
        wait_for_vectors(&index, MODEL_NAME, 2);
        wait_for_active(&index, MODEL_NAME);
        assert_eq!(
            vector_rows(&index, MODEL_NAME),
            vec![
                (
                    1,
                    reference_vector(MODEL_NAME, "alpha", TEST_DIM, Device::Cuda)
                ),
                (
                    2,
                    reference_vector(MODEL_NAME, "beta", TEST_DIM, Device::Cpu)
                ),
            ]
        );
    }

    fn wait_for_device(writer: &Writer, device: &str) -> EmbedView {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(view) = writer.jobs().embed()
                && view.device == device
            {
                return view;
            }
            assert!(
                Instant::now() < deadline,
                "health never showed {device}: {:?}",
                writer.jobs().embed()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_reranker_alone_on_cuda_counts_as_brains_own_gpu_memory() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::new(dir.path(), 600);
        let mut probe = fake.probe(Duration::ZERO).with_cap(2304);
        probe.hold();
        let cuda = AtomicBool::new(false);
        let mut rerank_mode = None;
        // No model on CUDA, so 600 MB free is no room
        let mode = apply_mode(
            Some(&mut probe),
            Work::Waits,
            None,
            None,
            &cuda,
            &mut rerank_mode,
        );
        assert_eq!(mode, Mode::Training);
        // The reranker is loaded and the embedder is not, so only the reranker's share is brain's own
        cuda.store(true, Ordering::SeqCst);
        fake.free(1100);
        let mode = apply_mode(
            Some(&mut probe),
            Work::Waits,
            None,
            None,
            &cuda,
            &mut rerank_mode,
        );
        assert_eq!(mode, Mode::Free);
        let rerank_mb = Gpu {
            vram_mb: 2304,
            ..Default::default()
        }
        .rerank_mb();
        assert_eq!(probe.held_mb(), rerank_mb + CONTEXT_MB);
        // The embedder's share is not counted, so 1000 MB free is no room for it
        fake.free(1000);
        let mode = apply_mode(
            Some(&mut probe),
            Work::Waits,
            None,
            None,
            &cuda,
            &mut rerank_mode,
        );
        assert_eq!(mode, Mode::Training);
    }

    #[test]
    fn ten_small_drains_trim_the_heap_at_most_once() {
        let trims = || TRIMS.with(Cell::get);
        let before = trims();
        let mut trim = HeapTrim::new();
        for _ in 0..10 {
            trim.drained(3);
            trim.settled();
        }
        assert!(trims() - before <= 1, "{} trims", trims() - before);
        // A backlog past the limit trims at once
        trim.drained(TRIM_BACKLOG + 1);
        trim.settled();
        assert_eq!(trims() - before, 1);
    }

    #[test]
    fn a_reranker_that_fails_on_cuda_shows_in_health_and_stays_off_for_the_quiet_window() {
        let dir = tempfile::tempdir().unwrap();
        let quiet = BLOCKED;
        let writer = Writer::spawn_with(
            &dir.path().join("index.db"),
            &dir.path().join("personal.db"),
            None,
            Some(Box::new(ModelReranker::out_of_memory(quiet))),
            None,
        )
        .unwrap();
        let docs = vec!["alpha".to_string()];
        let wait_for = |state: &str| {
            let deadline = Instant::now() + Duration::from_secs(30);
            while writer.jobs().rerank() != Some(state) {
                assert!(Instant::now() < deadline, "{:?}", writer.jobs().rerank());
                thread::sleep(Duration::from_millis(10));
            }
        };
        wait_for("cuda");
        assert_eq!(writer.rerank("alpha", &docs, rerank::BUDGET).unwrap(), None);
        wait_for("off (cuda failed)");
        // Still inside the window, so the reranker does not try CUDA again
        assert_eq!(writer.rerank("alpha", &docs, rerank::BUDGET).unwrap(), None);
        assert_eq!(writer.jobs().rerank(), Some("off (cuda failed)"));
    }

    #[test]
    fn a_hung_nvidia_smi_never_holds_a_write_and_counts_as_a_full_gpu() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("index.db");
        let personal = dir.path().join("personal.db");
        let fake = Fake::new(dir.path(), 5412);
        fake.hang();
        let writer = Writer::spawn_with(
            &index,
            &personal,
            Some(Box::new(HashEmbedder::new(
                MODEL_NAME,
                TEST_DIM,
                Device::Cuda,
            ))),
            None,
            Some(
                fake.probe(Duration::from_secs(5))
                    .with_timeout(CALL_TIMEOUT),
            ),
        )
        .unwrap();
        for (i, path) in ["notes/a.md", "notes/b.md", "notes/c.md"]
            .iter()
            .enumerate()
        {
            let started = Instant::now();
            writer
                .upsert_doc(Db::Index, doc(path), vec![chunk(0, "alpha")], vec![])
                .unwrap();
            assert!(
                started.elapsed() < NO_WAIT,
                "write {i} took {:?}",
                started.elapsed()
            );
        }
        wait_for_device(&writer, "cpu (gpu full)");
    }

    #[test]
    fn a_held_yield_lock_moves_embeds_to_the_cpu_until_it_is_free_for_the_quiet_window() {
        assert_eq!(QUIET, Duration::from_mins(1));
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("index.db");
        let personal = dir.path().join("personal.db");
        let lock = dir.path().join("ml.lock");
        fs::write(&lock, "").unwrap();
        let quiet = Duration::from_hours(1);
        let fake = Fake::new(dir.path(), 5412);
        let modes = Arc::new(Mutex::new(Vec::new()));
        let probe = fake
            .probe(Duration::from_secs(600))
            .with_yield_lock(&lock, quiet);
        let clock = probe.clock();
        let writer = Writer::spawn_with(
            &index,
            &personal,
            Some(Box::new(ModeLog {
                inner: HashEmbedder::new(MODEL_NAME, TEST_DIM, Device::Cuda),
                modes: Arc::clone(&modes),
            })),
            None,
            Some(probe),
        )
        .unwrap();
        wait_for_device(&writer, "cuda");

        // The ML job takes its exclusive lock the way `flock ~/ml.lock` does
        let job = fs::File::open(&lock).unwrap();
        job.lock().unwrap();
        writer
            .upsert_doc(
                Db::Index,
                doc("notes/a.md"),
                vec![chunk(0, "alpha")],
                vec![],
            )
            .unwrap();
        wait_for_vectors(&index, MODEL_NAME, 1);
        assert_eq!(
            vector_rows(&index, MODEL_NAME),
            vec![(
                1,
                reference_vector(MODEL_NAME, "alpha", TEST_DIM, Device::Cpu)
            )]
        );
        assert!(modes.lock().expect("modes").contains(&Mode::Training));
        let view = wait_for_device(&writer, "cpu (yield lock held)");
        assert_eq!(view.vram_used_mb, Some(640), "{view:?}");

        // The quiet window reads a clock the test holds still, so the freed lock counts as held
        job.unlock().unwrap();
        writer
            .upsert_doc(
                Db::Index,
                doc("notes/c.md"),
                vec![chunk(0, "gamma")],
                vec![],
            )
            .unwrap();
        wait_for_vectors(&index, MODEL_NAME, 2);
        assert_eq!(
            vector_rows(&index, MODEL_NAME)[1],
            (
                2,
                reference_vector(MODEL_NAME, "gamma", TEST_DIM, Device::Cpu)
            )
        );
        wait_for_device(&writer, "cpu (yield lock held)");
        clock.fetch_add(quiet.as_secs() + 1, Ordering::SeqCst);
        wait_for_device(&writer, "cuda");
        writer
            .upsert_doc(Db::Index, doc("notes/b.md"), vec![chunk(0, "beta")], vec![])
            .unwrap();
        wait_for_vectors(&index, MODEL_NAME, 3);
        assert_eq!(
            vector_rows(&index, MODEL_NAME)[2],
            (
                3,
                reference_vector(MODEL_NAME, "beta", TEST_DIM, Device::Cuda)
            )
        );
    }

    #[test]
    fn a_query_embed_checks_the_yield_lock_after_the_writer_wakes() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("ml.lock");
        fs::write(&lock, "").unwrap();
        let fake = Fake::new(dir.path(), 5412);
        let writer = Writer::spawn_with(
            &dir.path().join("index.db"),
            &dir.path().join("personal.db"),
            Some(hash_embedder(MODEL_NAME, Device::Cuda)),
            None,
            Some(
                fake.probe(Duration::from_secs(600))
                    .with_yield_lock(&lock, QUIET),
            ),
        )
        .unwrap();
        wait_for_device(&writer, "cuda");
        let job = fs::File::open(&lock).unwrap();
        job.lock().unwrap();
        let QueryVector::Ready(vector) = writer.embed_query_within("held", NO_WAIT).unwrap() else {
            panic!("no query vector");
        };
        assert_eq!(
            vector,
            reference_vector(MODEL_NAME, "held", TEST_DIM, Device::Cpu)
        );
    }

    /// Holds the writer inside one embed batch until released or stopped
    struct HeldEmbedder {
        stop: Arc<AtomicBool>,
        release: Arc<AtomicBool>,
        entered: Arc<AtomicBool>,
    }

    impl Embedder for HeldEmbedder {
        fn model_name(&self) -> &str {
            MODEL_NAME
        }

        fn dim(&self) -> i32 {
            TEST_DIM
        }

        fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<i8>>> {
            self.entered.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + BLOCKED;
            while Instant::now() < deadline
                && !self.stop.load(Ordering::SeqCst)
                && !self.release.load(Ordering::SeqCst)
            {
                thread::sleep(Duration::from_millis(10));
            }
            Ok(texts
                .iter()
                .map(|text| reference_vector(MODEL_NAME, text, TEST_DIM, Device::Cpu))
                .collect())
        }

        fn bind_stop(&mut self, stop: Arc<AtomicBool>) {
            self.stop = stop;
        }
    }

    struct ReleaseOnDrop(Arc<AtomicBool>);

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    struct CountingReranker(Arc<AtomicUsize>);

    impl Reranker for CountingReranker {
        fn score(&mut self, _query: &str, docs: &[String]) -> Result<Vec<f32>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(vec![0.5; docs.len()])
        }
    }

    #[test]
    fn a_rerank_checks_the_yield_lock_while_the_writer_is_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("ml.lock");
        fs::write(&lock, "").unwrap();
        let fake = Fake::new(dir.path(), 5412);
        let release = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let writer = Writer::spawn_with(
            &dir.path().join("index.db"),
            &dir.path().join("personal.db"),
            Some(Box::new(HeldEmbedder {
                stop: Arc::new(AtomicBool::new(false)),
                release: Arc::clone(&release),
                entered: Arc::clone(&entered),
            })),
            Some(Box::new(CountingReranker(Arc::clone(&calls)))),
            Some(
                fake.probe(Duration::from_secs(600))
                    .with_yield_lock(&lock, QUIET),
            ),
        )
        .unwrap();
        // Declared after the writer, so it drops first and the held embed ends before the writer joins
        let _release = ReleaseOnDrop(release);
        let docs = vec!["alpha".to_string()];
        let deadline = Instant::now() + Duration::from_secs(30);
        while writer
            .rerank("warm", &docs, rerank::BUDGET)
            .unwrap()
            .is_none()
        {
            assert!(Instant::now() < deadline, "the reranker never answered");
            thread::sleep(Duration::from_millis(10));
        }
        let before = calls.load(Ordering::SeqCst);

        writer
            .upsert_doc(
                Db::Index,
                doc("notes/a.md"),
                vec![chunk(0, "alpha")],
                vec![],
            )
            .unwrap();
        while !entered.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "the writer never reached the embed"
            );
            thread::sleep(Duration::from_millis(10));
        }
        // The ML job takes its lock while the writer sits inside the embed, so no flag shows it
        let job = fs::File::open(&lock).unwrap();
        job.lock().unwrap();
        let started = Instant::now();
        assert_eq!(writer.rerank("alpha", &docs, rerank::BUDGET).unwrap(), None);
        assert!(started.elapsed() < NO_WAIT);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            before,
            "reranked under the lock"
        );

        job.unlock().unwrap();
        assert!(
            writer
                .rerank("alpha", &docs, rerank::BUDGET)
                .unwrap()
                .is_some()
        );
    }
}
