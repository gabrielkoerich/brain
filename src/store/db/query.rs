use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use anyhow::Result;

use super::embed::load_of;
use super::run::apply_mode;
use super::{Models, PAUSE_POLL, QueryState, RerankJob, lock_models};
use crate::ml::gpu::{Mode, Work};
use crate::ml::rerank::Reranker;
use crate::store::jobs::Jobs;

/// A query embed sent ahead, so the caller runs full-text while it embeds
pub struct PendingVector {
    pub(super) state: Asked,
    pub(super) jobs: Arc<Jobs>,
}

pub(super) enum Asked {
    Done(QueryVector),
    Sent(mpsc::Receiver<Result<Option<Vec<i8>>>>),
}

impl PendingVector {
    /// Waits at most `wait` for the vector. A late one is dropped, cached and counted under `jobs.embed`
    pub fn wait(self, wait: Duration) -> Result<QueryVector> {
        let rx = match self.state {
            Asked::Done(vector) => return Ok(vector),
            Asked::Sent(rx) => rx,
        };
        match rx.recv_timeout(wait) {
            Ok(result) => Ok(match result? {
                Some(vector) => QueryVector::Ready(vector),
                None => QueryVector::Unavailable,
            }),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.jobs.fallback("embed");
                Ok(QueryVector::TimedOut)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(anyhow::anyhow!("writer stopped")),
        }
    }
}

/// The answer to a query embed that may not come in time
pub enum QueryVector {
    Ready(Vec<i8>),
    /// No embedder, or it failed
    Unavailable,
    /// The embedder was busy past the wait
    TimedOut,
}

/// How many query vectors a writer keeps
const QUERY_CACHE: usize = 256;

/**
 * The vectors of recent queries. The query thread adds each one it embeds, also after the search
 * that asked gave up waiting, so the same query next time skips an embedder deep in a group. The
 * lock is held for one lookup or one insert and never across an embed
 **/
#[derive(Default)]
pub(super) struct QueryCache(Mutex<VecDeque<(String, Vec<i8>)>>);

impl QueryCache {
    fn entries(&self) -> MutexGuard<'_, VecDeque<(String, Vec<i8>)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn get(&self, text: &str) -> Option<Vec<i8>> {
        self.entries()
            .iter()
            .find(|(cached, _)| cached == text)
            .map(|(_, vector)| vector.clone())
    }

    fn put(&self, text: &str, vector: &[i8]) {
        let mut entries = self.entries();
        if entries.iter().any(|(cached, _)| cached == text) {
            return;
        }

        if entries.len() == QUERY_CACHE {
            entries.pop_front();
        }
        entries.push_back((text.to_string(), vector.to_vec()));
    }
}

pub(super) fn query_loop(state: QueryState) {
    let QueryState {
        rx,
        models,
        waiting,
        rerank_tx,
        rerank_cuda,
        training,
        stop,
        queries,
        jobs,
    } = state;
    loop {
        // A shutdown with a writer clone alive keeps the queue open, so the flag ends the loop
        if stop.load(Ordering::SeqCst) {
            break;
        }

        let job = match rx.recv_timeout(PAUSE_POLL) {
            Ok(job) => job,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let result = embed_query(
            &models,
            rerank_tx.as_ref(),
            &rerank_cuda,
            &training,
            &jobs,
            &job.text,
        );
        if let Some(vector) = &result {
            queries.put(&job.text, vector);
        }
        waiting.fetch_sub(1, Ordering::SeqCst);
        let _ = job.reply.send(Ok(result));
    }
}

/// The writer's last GPU check may be old, so a training job that started since moves the models first
fn embed_query(
    models: &Mutex<Models>,
    rerank_tx: Option<&mpsc::Sender<RerankJob>>,
    rerank_cuda: &AtomicBool,
    training: &AtomicBool,
    jobs: &Jobs,
    text: &str,
) -> Option<Vec<i8>> {
    let mut held = lock_models(models);
    let held = &mut *held;
    held.embedder.as_ref()?;
    let mode = apply_mode(
        held.gpu.as_mut(),
        Work::Waits,
        held.embedder.as_mut(),
        rerank_tx,
        rerank_cuda,
        &mut held.rerank_mode,
    );
    training.store(mode == Mode::Training, Ordering::SeqCst);
    let embedder = held.embedder.as_mut()?;
    let result = embedder.embed_query(text);
    // The first query loads the model, and an idle writer does not wake to show it
    jobs.set_embedder(load_of(embedder.as_ref()));
    match result {
        Ok(vector) => Some(vector),
        Err(err) => {
            eprintln!("query embed: {err:#}");
            None
        }
    }
}

pub(super) fn rerank_loop(
    mut reranker: Box<dyn Reranker>,
    rx: &mpsc::Receiver<RerankJob>,
    stop: &AtomicBool,
    jobs: &Jobs,
    cuda: &AtomicBool,
) {
    if let Some(model) = reranker.model() {
        jobs.set_rerank_model(model);
    }

    if !stop.load(Ordering::SeqCst) {
        reranker.warm();
    }
    jobs.set_rerank(reranker.state());
    cuda.store(reranker.loaded_on_cuda(), Ordering::SeqCst);
    // The quiet window after a CUDA failure ends with no job, so an idle wait wakes to show it
    loop {
        // A shutdown with a writer clone alive keeps the queue open, so the flag ends the loop
        if stop.load(Ordering::SeqCst) {
            break;
        }

        let job = match rx.recv_timeout(PAUSE_POLL) {
            Ok(job) => Some(job),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match job {
            None => {}
            Some(RerankJob::SetMode(mode)) => {
                if !stop.load(Ordering::SeqCst) {
                    reranker.set_mode(mode);
                }
            }
            Some(RerankJob::Score {
                query,
                docs,
                deadline,
                reply,
            }) => {
                if stop.load(Ordering::SeqCst) || Instant::now() >= deadline || !reranker.usable() {
                    let _ = reply.send(Ok(None));
                    continue;
                }
                let result = match reranker.score(&query, &docs) {
                    Ok(scores) => Ok(Some(scores)),
                    Err(err) => {
                        eprintln!("rerank: {err:#}");
                        Ok(None)
                    }
                };
                let _ = reply.send(result);
            }
        }
        jobs.set_rerank(reranker.state());
        cuda.store(reranker.loaded_on_cuda(), Ordering::SeqCst);
    }
}
