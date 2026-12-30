use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use std::{fs, slice};

use anyhow::{Context, Result, bail};
use fastembed::{
    EmbeddingModel, OutputKey, Pooling, QuantizationMode, TextEmbedding, TextInitOptions,
    TokenizerFiles, UserDefinedEmbeddingModel,
};
use hf_hub::api::sync::{ApiBuilder, ApiRepo};
use sha2::{Digest as _, Sha256};

use crate::config::batch_cap;
use crate::ml::device::{Device, execution_providers, unload};
use crate::ml::gpu::{Mode, QUIET};
use crate::text::fsio::atomic_write;
use crate::{
    ml::{hub, rows_first},
    text::chunk,
};

/// Stored with every vector. A different string is a different set
pub const MODEL_NAME: &str = "embeddinggemma-300m-int8-w350-each-title";
pub const MODEL_DIM: i32 = 768;
/// CPU and CUDA vectors of one text stay inside this many counts
pub const DEVICE_TOLERANCE: i32 = 2;

/// fastembed stops at 512 model tokens, prompt included. A chunk is up to `CHUNK_TOKENS` cl100k
/// tokens, so `embed` splits it into windows of this size and keeps one vector for each
const WINDOW_TOKENS: usize = 350;

/// One loaded model, which a test replaces
trait Session: Send {
    fn run(&mut self, inputs: &[String]) -> Result<Vec<Vec<f32>>>;
}

impl Session for TextEmbedding {
    fn run(&mut self, inputs: &[String]) -> Result<Vec<Vec<f32>>> {
        // Dynamic int8 on the CPU rescales each batch, so one call stays one batch
        self.embed(inputs, None)
            .context("embed EmbeddingGemma-300M")
    }
}

type Loader = Box<dyn FnMut(Device, usize) -> Result<Box<dyn Session>> + Send>;

fn load_session(device: Device, vram_bytes: usize) -> Result<Box<dyn Session>> {
    Ok(Box::new(load_gemma(device, vram_bytes)?))
}

const DOCUMENT_PROMPT: &str = "title: none | text: ";
const QUERY_PROMPT: &str = "task: search result | query: ";

pub trait Embedder: Send {
    fn model_name(&self) -> &str;
    fn dim(&self) -> i32;
    fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<i8>>>;
    /// Like `embed`, for chunks that come with the title of their doc. A model with no place for a
    /// title embeds the text alone
    fn embed_titled(&mut self, docs: &[(String, String)]) -> Result<Vec<Vec<i8>>> {
        let texts: Vec<String> = docs.iter().map(|(_, text)| text.clone()).collect();
        self.embed(&texts)
    }
    fn embed_query(&mut self, text: &str) -> Result<Vec<i8>> {
        self.embed(slice::from_ref(&text.to_string()))?
            .into_iter()
            .next()
            .context("embed returned no vector")
    }
    // The writer sets this flag on panic so a blocked embed returns
    fn bind_stop(&mut self, _stop: Arc<AtomicBool>) {}
    // The writer calls this before each batch, so training gets the whole GPU
    fn set_mode(&mut self, _mode: Mode) {}
    /// Where the next embed runs
    fn device(&self) -> Device {
        Device::Cpu
    }
    /// Where embeds run while the GPU is free, CPU when the host has no card
    fn preferred(&self) -> Device {
        Device::Cpu
    }
    /// Whether the model sits in GPU memory now
    fn loaded_on_cuda(&self) -> bool {
        false
    }
    /// Whether the model is in memory, on either device. One that is not loads on the next embed
    fn loaded(&self) -> bool {
        true
    }
    /// How many chunks the writer embeds in one group on the current device
    fn batch_size(&self) -> usize {
        CPU_BATCH
    }
}

pub struct GemmaEmbedder {
    preferred: Device,
    device: Device,
    model: Option<Box<dyn Session>>,
    loader: Loader,
    /// The CUDA arena limit
    vram_bytes: usize,
    /// Texts per batch while on CUDA
    cuda_batch: usize,
    /// When CUDA last failed. The embedder stays on the CPU until the quiet window passes
    failed: Option<Instant>,
    quiet: Duration,
    /// Set by the writer so a long group ends between windows
    stop: Option<Arc<AtomicBool>>,
}

impl GemmaEmbedder {
    pub fn new(device: Device, vram_bytes: usize) -> Self {
        Self {
            preferred: device,
            device,
            model: None,
            loader: Box::new(load_session),
            vram_bytes,
            cuda_batch: CPU_BATCH,
            failed: None,
            quiet: QUIET,
            stop: None,
        }
    }

    /// Sets the batch size on CUDA, the CPU keeps `CPU_BATCH`. The arena share caps it for the loaded file
    #[must_use]
    pub fn with_cuda_batch(mut self, batch: usize) -> Self {
        self.cuda_batch = batch.max(1);
        self
    }

    /// Never loads. A real model fetches 300 MB, and a test that ends during its load can crash at exit
    #[cfg(test)]
    pub(crate) fn that_never_loads(device: Device, vram_bytes: usize) -> Self {
        let mut embedder = Self::new(device, vram_bytes);
        embedder.loader = Box::new(|_, _| bail!("no model in this test"));
        embedder
    }

    fn stopped(&self) -> bool {
        self.stop
            .as_ref()
            .is_some_and(|stop| stop.load(Ordering::Relaxed))
    }

    fn cuda_failed_lately(&self) -> bool {
        self.failed.is_some_and(|at| at.elapsed() < self.quiet)
    }

    fn embed_prepared(&mut self, inputs: &[String]) -> Result<Vec<Vec<i8>>> {
        let floats = self.embed_checked(inputs)?;
        Ok(floats.iter().map(|vector| quantize(vector)).collect())
    }

    fn embed_checked(&mut self, inputs: &[String]) -> Result<Vec<Vec<f32>>> {
        let floats = match self.embed_floats(inputs) {
            Err(err) if self.device == Device::Cuda && !self.stopped() => {
                self.after_cuda_failure(inputs, &err)?
            }
            other => other?,
        };
        for vector in &floats {
            if vector.len() != usize::try_from(MODEL_DIM).unwrap_or(0) {
                bail!("embedding dim {} != {MODEL_DIM}", vector.len());
            }
        }
        Ok(floats)
    }

    /// A failure on the card moves the embed to the CPU until the quiet window passes
    fn after_cuda_failure(
        &mut self,
        inputs: &[String],
        err: &anyhow::Error,
    ) -> Result<Vec<Vec<f32>>> {
        unload(&mut self.model);
        eprintln!(
            "embed: cuda failed, on the cpu for {}s: {err:#}",
            self.quiet.as_secs()
        );
        self.failed = Some(Instant::now());
        self.device = Device::Cpu;
        self.embed_floats(inputs)
    }

    fn embed_floats(&mut self, inputs: &[String]) -> Result<Vec<Vec<f32>>> {
        let stop = self.stop.clone();
        // Read here, so a retry on the CPU after a CUDA failure drops to the CPU size
        let batch = self.batch_size();
        embed_bucketed(
            inputs,
            batch,
            || stop.as_ref().is_some_and(|s| s.load(Ordering::Relaxed)),
            |texts| self.embed_batch(texts),
        )
    }

    fn embed_batch(&mut self, inputs: &[String]) -> Result<Vec<Vec<f32>>> {
        if self.model.is_none() {
            self.model = Some((self.loader)(self.device, self.vram_bytes)?);
        }
        let Some(model) = self.model.as_mut() else {
            bail!("embedding model did not load");
        };
        model.run(inputs)
    }
}

fn device_for(mode: Mode, preferred: Device) -> Device {
    match mode {
        Mode::Free => preferred,
        Mode::Training => Device::Cpu,
    }
}

impl Embedder for GemmaEmbedder {
    fn model_name(&self) -> &str {
        MODEL_NAME
    }

    fn dim(&self) -> i32 {
        MODEL_DIM
    }

    fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<i8>>> {
        let mut inputs = Vec::new();
        let mut counts = Vec::with_capacity(texts.len());
        for text in texts {
            if self.stopped() {
                bail!("embed stopped");
            }
            let parts = windows(text, WINDOW_TOKENS);
            counts.push(parts.len());
            inputs.extend(parts.iter().map(|part| document_text(part)));
        }
        let floats = self.embed_checked(&inputs)?;
        Ok(per_text(&floats, &counts))
    }

    fn embed_titled(&mut self, docs: &[(String, String)]) -> Result<Vec<Vec<i8>>> {
        let mut inputs = Vec::new();
        let mut counts = Vec::with_capacity(docs.len());
        for (title, text) in docs {
            if self.stopped() {
                bail!("embed stopped");
            }
            let parts = windows(text, WINDOW_TOKENS);
            counts.push(parts.len());
            inputs.extend(parts.iter().map(|part| titled_text(title, part)));
        }
        let floats = self.embed_checked(&inputs)?;
        Ok(per_text(&floats, &counts))
    }

    fn embed_query(&mut self, text: &str) -> Result<Vec<i8>> {
        self.embed_prepared(&[query_text(text)])?
            .into_iter()
            .next()
            .context("embed returned no vector")
    }

    fn bind_stop(&mut self, stop: Arc<AtomicBool>) {
        self.stop = Some(stop);
    }

    fn set_mode(&mut self, mode: Mode) {
        let device = if self.cuda_failed_lately() {
            Device::Cpu
        } else {
            device_for(mode, self.preferred)
        };
        if device != self.device {
            // Dropping the session unloads the model, which frees the GPU memory
            self.device = device;
            unload(&mut self.model);
        }
    }

    fn device(&self) -> Device {
        self.device
    }

    fn preferred(&self) -> Device {
        self.preferred
    }

    fn loaded_on_cuda(&self) -> bool {
        self.device == Device::Cuda && self.model.is_some()
    }

    fn loaded(&self) -> bool {
        self.model.is_some()
    }

    fn batch_size(&self) -> usize {
        match self.device {
            Device::Cpu => CPU_BATCH,
            Device::Cuda => self
                .cuda_batch
                .min(batch_cap(self.vram_bytes).unwrap_or(1))
                .max(1),
        }
    }
}

/// Consecutive pieces of at most `size` tokens that together hold the whole text
pub(crate) fn windows(text: &str, size: usize) -> Vec<String> {
    let tokens = chunk::encode_tokens(text);
    if tokens.len() <= size {
        return vec![text.to_string()];
    }
    let mut out = Vec::new();
    let mut start = 0;
    while start < tokens.len() {
        let mut end = (start + size).min(tokens.len());
        // A cut inside a multi-byte character does not decode, so move it on
        let piece = loop {
            if let Some(piece) = chunk::decode_tokens(&tokens[start..end]) {
                break piece;
            }
            if end == tokens.len() {
                break String::new();
            }
            end += 1;
        };
        out.push(piece);
        start = end;
    }
    out
}

/// The byte offset in `text` where each window the embedder cuts from it starts, one for each
/// vector row of a chunk embedded from `text`
pub(crate) fn window_starts(text: &str) -> Vec<usize> {
    let mut at = 0;
    windows(text, WINDOW_TOKENS)
        .iter()
        .map(|piece| {
            let start = at;
            at += piece.len();
            start
        })
        .collect()
}

/// Each run of `counts[i]` window vectors, quantized and laid end to end as one text's vector
fn per_text(floats: &[Vec<f32>], counts: &[usize]) -> Vec<Vec<i8>> {
    let mut rest = floats;
    counts
        .iter()
        .map(|&count| {
            let (group, tail) = rest.split_at(count);
            rest = tail;
            group.iter().flat_map(|vector| quantize(vector)).collect()
        })
        .collect()
}

/// A batch on the CPU holds at most this many texts. A larger one only grows the padded tensors
pub const CPU_BATCH: usize = 8;
/// The longest text of a bucket is at most this many times the shortest, below `BUCKET_FLOOR`
/// bytes everything counts as equal
const BUCKET_RATIO: usize = 2;
const BUCKET_FLOOR: usize = 64;

/// Groups text indexes of similar length, so a short text does not pay for the padding of a long
/// one. Bytes stand in for tokens. Buckets run shortest first, and each lists its indexes in order,
/// at most `max` of them
pub(crate) fn length_buckets<S: AsRef<str>>(texts: &[S], max: usize) -> Vec<Vec<usize>> {
    let mut order: Vec<usize> = (0..texts.len()).collect();
    order.sort_by_key(|&i| (texts[i].as_ref().len(), i));
    let mut buckets: Vec<Vec<usize>> = Vec::new();
    let mut shortest = 0;
    for i in order {
        let len = texts[i].as_ref().len().max(BUCKET_FLOOR);
        match buckets.last_mut() {
            Some(bucket) if bucket.len() < max && len <= shortest * BUCKET_RATIO => {
                bucket.push(i);
            }
            _ => {
                shortest = len;
                buckets.push(vec![i]);
            }
        }
    }
    buckets
}

/// Runs `run` once per length bucket and returns the vectors in the order of `texts`. It returns
/// an error before the next bucket once `stopped` answers true. A bucket holds at most `max` texts
pub(crate) fn embed_bucketed<T: Default + Clone>(
    texts: &[String],
    max: usize,
    stopped: impl Fn() -> bool,
    mut run: impl FnMut(&[String]) -> Result<Vec<T>>,
) -> Result<Vec<T>> {
    let mut out = vec![T::default(); texts.len()];
    for bucket in length_buckets(texts, max) {
        if stopped() {
            bail!("embed stopped");
        }
        let batch: Vec<String> = bucket.iter().map(|&i| texts[i].clone()).collect();
        let vectors = run(&batch)?;
        if vectors.len() != bucket.len() {
            bail!(
                "embed returned {} vectors for {} texts",
                vectors.len(),
                bucket.len()
            );
        }
        for (&i, vector) in bucket.iter().zip(vectors) {
            out[i] = vector;
        }
    }
    Ok(out)
}

/// Characters of a title the model reads. The window keeps the rest of its 512 tokens
const TITLE_CHARS: usize = 80;

/// A window in the model's document form with the title of its doc in the title slot, so two chunks
/// with like text from different notes or sessions do not embed alike
pub fn titled_text(title: &str, text: &str) -> String {
    let title: String = title
        .chars()
        .map(|c| if c == '|' || c.is_control() { ' ' } else { c })
        .take(TITLE_CHARS)
        .collect();
    let title = title.trim();
    if title.is_empty() {
        return document_text(text);
    }
    format!("title: {title} | text: {text}")
}

pub fn document_text(text: &str) -> String {
    format!("{DOCUMENT_PROMPT}{text}")
}

pub fn query_text(text: &str) -> String {
    format!("{QUERY_PROMPT}{text}")
}

pub fn quantize(values: &[f32]) -> Vec<i8> {
    let norm = values.iter().map(|value| value * value).sum::<f32>().sqrt();
    values
        .iter()
        .map(|value| {
            let unit = if norm > 0.0 { value / norm } else { 0.0 };
            quantize_unit(unit)
        })
        .collect()
}

pub fn int8_within(left: &[i8], right: &[i8], tol: i32) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| (i32::from(*a) - i32::from(*b)).abs() <= tol)
}

pub(crate) const GEMMA_REPO: &str = "onnx-community/embeddinggemma-300m-ONNX";
pub(crate) const GEMMA_FILE: &str = "onnx/model_quantized.onnx";
pub(crate) const GEMMA_DATA: &str = "onnx/model_quantized.onnx_data";
/**
 * Loads the int8 graph on both devices, rewritten to gather token rows before it dequantizes them,
 * and a graph that cannot be rewritten loads as it is. The hub's fp16 export ran 24 counts from the
 * CPU vectors on a 6 GB card, past `DEVICE_TOLERANCE`, and its query vectors found no hits (2026-11-04)
 **/
pub(crate) fn load_gemma(device: Device, vram_bytes: usize) -> Result<TextEmbedding> {
    load_or_stock(
        rows_first_model(),
        |model| load_user_defined(model, device, vram_bytes),
        || load_stock(device, vram_bytes),
    )
}

/// Loads the rewritten graph, and the stock one when that cannot be built or ONNX Runtime rejects
/// it. A rejected cached graph is removed, so the next load rewrites it
fn load_or_stock<M, T>(
    rows: Result<(M, PathBuf)>,
    load: impl FnOnce(M) -> Result<T>,
    stock: impl FnOnce() -> Result<T>,
) -> Result<T> {
    match rows {
        Ok((model, kept)) => load(model).or_else(|err| {
            eprintln!("embed: row lookup graph rejected, loading the stock graph: {err:#}");
            if let Err(err) = fs::remove_file(&kept) {
                eprintln!("embed: remove {}: {err}", kept.display());
            }
            stock()
        }),
        Err(err) => {
            eprintln!("embed: row lookup graph unavailable, loading the stock graph: {err:#}");
            stock()
        }
    }
}

/// Bump it when `rows_first` changes, so a kept graph from an older rewriter is not loaded
const REWRITER_VERSION: u32 = 1;

fn kept_path(original_path: &Path, original: &[u8], version: u32) -> Result<PathBuf> {
    let hash = Sha256::digest(original);
    let prefix = u64::from_be_bytes(hash[..8].try_into().context("hash prefix")?);
    Ok(original_path.with_file_name(format!(
        "model_quantized.{prefix:016x}.v{version}.rows.onnx"
    )))
}

/// The kept rewritten graph, or the result of `rewrite` written to `kept`
fn kept_graph(kept: &Path, rewrite: impl FnOnce() -> Result<Vec<u8>>) -> Result<Vec<u8>> {
    if let Ok(graph) = fs::read(kept) {
        return Ok(graph);
    }
    let graph = rewrite()?;
    // A read-only cache, as the sandboxed bench has, rewrites the graph on each load instead
    if let Err(err) = atomic_write(kept, &graph) {
        eprintln!("embed: keep {}: {err:#}", kept.display());
    }
    Ok(graph)
}

/// The graph as the model hub ships it, which builds the whole fp32 token table on every run
pub(crate) fn load_stock(device: Device, vram_bytes: usize) -> Result<TextEmbedding> {
    let options = TextInitOptions::new(EmbeddingModel::EmbeddingGemma300MQ)
        .with_show_download_progress(false)
        .with_execution_providers(execution_providers(device, vram_bytes));
    TextEmbedding::try_new(options).context("load EmbeddingGemma-300M int8")
}

fn load_user_defined(
    model: UserDefinedEmbeddingModel,
    device: Device,
    vram_bytes: usize,
) -> Result<TextEmbedding> {
    let options = TextInitOptions::new(EmbeddingModel::EmbeddingGemma300MQ)
        .with_execution_providers(execution_providers(device, vram_bytes));
    TextEmbedding::try_new_from_user_defined(model, options.into())
        .context("load EmbeddingGemma-300M int8 with row lookup")
}

fn gemma_repo() -> Result<ApiRepo> {
    Ok(ApiBuilder::new()
        .with_cache_dir(hub::cache_dir())
        .with_progress(false)
        .build()
        .context("open the model hub")?
        .model(GEMMA_REPO.to_string()))
}

fn hub_path(repo: &ApiRepo, name: &str) -> Result<PathBuf> {
    hub::hub_get(repo, GEMMA_REPO, name)
}

fn hub_bytes(repo: &ApiRepo, name: &str) -> Result<Vec<u8>> {
    let path = hub_path(repo, name)?;
    fs::read(&path).with_context(|| format!("read {}", path.display()))
}

fn tokenizer_files(repo: &ApiRepo) -> Result<TokenizerFiles> {
    Ok(TokenizerFiles {
        tokenizer_file: hub_bytes(repo, "tokenizer.json")?,
        config_file: hub_bytes(repo, "config.json")?,
        special_tokens_map_file: hub_bytes(repo, "special_tokens_map.json")?,
        tokenizer_config_file: hub_bytes(repo, "tokenizer_config.json")?,
    })
}

/// The same pooling, quantization and output as fastembed's own `EmbeddingGemma300MQ`. The rewritten
/// graph is kept beside the original, named by the hash of the original and the rewriter version, so a
/// changed upstream file or rewriter is rewritten again
fn rows_first_model() -> Result<(UserDefinedEmbeddingModel, PathBuf)> {
    let repo = gemma_repo()?;
    let original_path = hub_path(&repo, GEMMA_FILE)?;
    let original =
        fs::read(&original_path).with_context(|| format!("read {}", original_path.display()))?;
    let kept = kept_path(&original_path, &original, REWRITER_VERSION)?;
    let graph = kept_graph(&kept, || rows_first::rows_first(&original))?;
    let data_name = GEMMA_DATA.rsplit('/').next().unwrap_or(GEMMA_DATA);
    let mut model = UserDefinedEmbeddingModel::new(graph, tokenizer_files(&repo)?)
        .with_pooling(Pooling::Mean)
        .with_quantization(QuantizationMode::Dynamic)
        .with_external_initializer(data_name.to_string(), hub_bytes(&repo, GEMMA_DATA)?);
    model.output_key = Some(OutputKey::ByName("sentence_embedding"));
    Ok((model, kept))
}

#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "the branches above keep scaled within -127 to 127, a whole number"
)]
fn quantize_unit(value: f32) -> i8 {
    let scaled = (value * 127.0).round();
    if scaled >= 127.0 {
        127
    } else if scaled <= -127.0 {
        -127
    } else {
        scaled as i8
    }
}

#[cfg(test)]
pub struct HashEmbedder {
    model: String,
    dim: i32,
    preferred: Device,
    device: Device,
}

#[cfg(test)]
impl HashEmbedder {
    pub fn new(model: impl Into<String>, dim: i32, device: Device) -> Self {
        Self {
            model: model.into(),
            dim,
            preferred: device,
            device,
        }
    }
}

#[cfg(test)]
impl Embedder for HashEmbedder {
    fn model_name(&self) -> &str {
        &self.model
    }

    fn dim(&self) -> i32 {
        self.dim
    }

    fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<i8>>> {
        Ok(texts
            .iter()
            .map(|text| reference_vector(&self.model, text, self.dim, self.device))
            .collect())
    }

    fn set_mode(&mut self, mode: Mode) {
        self.device = device_for(mode, self.preferred);
    }

    fn device(&self) -> Device {
        self.device
    }

    fn preferred(&self) -> Device {
        self.preferred
    }
}

#[cfg(test)]
pub fn reference_vector(model: &str, text: &str, dim: i32, device: Device) -> Vec<i8> {
    let mut hasher = Sha256::new();
    hasher.update(model.as_bytes());
    hasher.update([0]);
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    let width = usize::try_from(dim).unwrap_or(0);
    let mut out = Vec::with_capacity(width);
    for i in 0..width {
        let wrapped = i32::from(digest[i % digest.len()]) % 127;
        let mut value = i8::try_from(wrapped).unwrap_or(0) - 63;
        if device == Device::Cuda && i == 0 {
            value = value.saturating_add(1);
        }
        out.push(value);
    }
    out
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    use std::mem::MaybeUninit;
    use std::sync::atomic::AtomicU64;
    use std::{fs, slice, thread};
    #[cfg(target_os = "macos")]
    use std::{mem, process};

    use super::*;
    use std::sync::Mutex;

    use crate::config::Gpu;
    use crate::ml::device::trim_heap;
    use crate::testing::BLOCKED;

    #[test]
    fn gemma_model_is_int8_768() {
        let info = TextEmbedding::get_model_info(&EmbeddingModel::EmbeddingGemma300MQ)
            .expect("model info");
        assert_eq!(info.dim, 768);
        assert!(info.model_file.contains("quantized"), "{}", info.model_file);
        assert_eq!(MODEL_DIM, 768);
        assert_eq!(MODEL_NAME, "embeddinggemma-300m-int8-w350-each-title");
    }

    #[test]
    fn windows_cover_the_tail_of_a_long_chunk() {
        let head = "alpha ".repeat(800);
        let text = format!("{head}zebrafinch nesting notes");
        let parts = windows(&text, WINDOW_TOKENS);
        assert!(parts.len() >= 3, "{}", parts.len());
        assert_eq!(parts.concat(), text);
        assert!(parts.last().unwrap().contains("zebrafinch"));
        assert_eq!(windows("short", WINDOW_TOKENS), vec!["short".to_string()]);
    }

    #[test]
    fn window_starts_are_where_each_embedded_window_begins_in_the_text() {
        let text = format!(
            "## user\n\n{}\n\n## assistant\n\nné café {}",
            "alpha ".repeat(500),
            "bravo ".repeat(400)
        );
        let parts = windows(&text, WINDOW_TOKENS);
        let starts = window_starts(&text);
        assert_eq!(starts.len(), parts.len());
        assert!(starts.len() >= 3, "{starts:?}");
        for (at, part) in parts.iter().enumerate() {
            let end = starts.get(at + 1).copied().unwrap_or(text.len());
            assert_eq!(&text[starts[at]..end], part.as_str());
        }
        assert_eq!(window_starts("short"), [0]);
    }

    #[test]
    fn each_window_keeps_its_own_vector_end_to_end() {
        let floats = vec![vec![1.0, 0.0], vec![0.0, 2.0], vec![3.0, 4.0]];
        let texts = per_text(&floats, &[2, 1]);
        assert_eq!(texts, vec![vec![127, 0, 0, 127], vec![76, 102]]);
    }

    #[test]
    #[ignore = "downloads EmbeddingGemma-300M"]
    fn live_tail_only_match_is_found_by_vector_search() {
        let tail =
            "The zebra finch builds its nest from dry grass and feathers inside a hollow log.";
        let filler = "Quarterly invoice totals were reconciled against the ledger. ".repeat(60);
        let long = format!("{filler}{tail}");
        let other = format!("{filler}Delivery trucks were scheduled for the northern depot.");
        let mut embedder = GemmaEmbedder::new(Device::Cpu, 0);
        let docs = embedder.embed(&[long, other]).unwrap();
        let query = embedder
            .embed_query("where does a zebra finch build its nest")
            .unwrap();
        let dot = |a: &[i8], b: &[i8]| -> i64 {
            a.iter()
                .zip(b)
                .map(|(x, y)| i64::from(*x) * i64::from(*y))
                .sum()
        };
        assert!(dot(&query, &docs[0]) > dot(&query, &docs[1]));
    }

    fn mixed_texts() -> Vec<String> {
        [1, 300, 5, 80, 900, 12, 300, 40, 2000, 7, 150, 61]
            .iter()
            .map(|n| "w".repeat(*n))
            .collect()
    }

    #[test]
    fn buckets_cover_every_text_once_and_keep_similar_lengths() {
        let texts = mixed_texts();
        let buckets = length_buckets(&texts, CPU_BATCH);
        let mut seen: Vec<usize> = buckets.iter().flatten().copied().collect();
        seen.sort_unstable();
        assert_eq!(seen, (0..texts.len()).collect::<Vec<_>>());
        for bucket in &buckets {
            assert!(bucket.len() <= CPU_BATCH);
            let lens: Vec<usize> = bucket
                .iter()
                .map(|&i| texts[i].len().max(BUCKET_FLOOR))
                .collect();
            let (min, max) = (lens.iter().min().unwrap(), lens.iter().max().unwrap());
            assert!(*max <= *min * BUCKET_RATIO, "{lens:?}");
        }
        assert!(buckets.len() < texts.len());
        assert_eq!(length_buckets::<String>(&[], CPU_BATCH).len(), 0);
    }

    /// Stands in for a model that pools with a mask. Padding to the longest text of the batch has no effect
    fn masked_model(batch: &[String]) -> Vec<Vec<i8>> {
        batch
            .iter()
            .map(|text| reference_vector(MODEL_NAME, text, 16, Device::Cpu))
            .collect()
    }

    /// Stands in for a model whose pooled vector reads the padding, so it moves with the batch
    fn leaky_model(batch: &[String]) -> Vec<Vec<i8>> {
        let longest = batch.iter().map(String::len).max().unwrap_or(0);
        let pad = i8::try_from(longest / 10).unwrap_or(100);
        masked_model(batch)
            .into_iter()
            .map(|v| v.into_iter().map(|c| c.saturating_add(pad)).collect())
            .collect()
    }

    fn alone_matches_batched(model: fn(&[String]) -> Vec<Vec<i8>>) -> bool {
        let texts = mixed_texts();
        let batched = embed_bucketed(&texts, CPU_BATCH, || false, |b| Ok(model(b))).unwrap();
        texts.iter().zip(&batched).all(|(text, vector)| {
            let alone =
                embed_bucketed(slice::from_ref(text), CPU_BATCH, || false, |b| Ok(model(b)))
                    .unwrap();
            int8_within(&alone[0], vector, DEVICE_TOLERANCE)
        })
    }

    #[test]
    fn a_vector_does_not_depend_on_its_batch() {
        assert!(alone_matches_batched(masked_model));
    }

    #[test]
    fn the_invariance_check_fails_when_padding_leaks_into_the_vector() {
        assert!(!alone_matches_batched(leaky_model));
    }

    /// Many more texts than a bucket, in the lengths of a real backlog
    fn backlog_texts() -> Vec<String> {
        (0..100)
            .map(|i| "w".repeat([3, 70, 90, 300, 640, 1400][i % 6] + i))
            .collect()
    }

    #[test]
    fn batches_of_8_and_32_store_the_same_vectors() {
        let texts = backlog_texts();
        let run = |max, model: fn(&[String]) -> Vec<Vec<i8>>| {
            embed_bucketed(&texts, max, || false, |b| Ok(model(b))).unwrap()
        };
        assert_eq!(run(8, masked_model), run(32, masked_model));
        assert_ne!(
            run(8, leaky_model),
            run(32, leaky_model),
            "the check must see a model that reads its padding"
        );
        assert!(
            length_buckets(&texts, 32).iter().any(|b| b.len() > 8),
            "32 must fill buckets past 8"
        );
    }

    #[test]
    fn the_cpu_embedder_uses_8_and_cuda_takes_its_batch() {
        let mut embedder = GemmaEmbedder::new(Device::Cpu, 0).with_cuda_batch(32);
        assert_eq!(embedder.batch_size(), 8);
        embedder.device = Device::Cuda;
        assert_eq!(embedder.batch_size(), 32);
        embedder.set_mode(Mode::Training);
        assert_eq!(
            embedder.batch_size(),
            8,
            "training moves the embed to the CPU"
        );
        assert_eq!(GemmaEmbedder::new(Device::Cuda, 0).batch_size(), 8);
    }

    struct Fake;

    impl Session for Fake {
        fn run(&mut self, inputs: &[String]) -> Result<Vec<Vec<f32>>> {
            Ok(inputs.iter().map(|_| vec![0.5; 768]).collect())
        }
    }

    type Calls = Arc<Mutex<Vec<Device>>>;

    fn fake_embedder(fails_on: Option<Device>) -> (GemmaEmbedder, Calls) {
        let calls = Calls::default();
        let seen = Arc::clone(&calls);
        let mut embedder = GemmaEmbedder::new(Device::Cuda, 1 << 32).with_cuda_batch(32);
        embedder.loader = Box::new(move |device, _| {
            seen.lock().unwrap().push(device);
            if fails_on == Some(device) {
                bail!("did not load");
            }
            Ok(Box::new(Fake))
        });
        (embedder, calls)
    }

    #[test]
    fn cuda_loads_int8_once_and_keeps_it() {
        let texts = vec!["a note".to_string()];
        let (mut embedder, calls) = fake_embedder(None);
        embedder.embed(&texts).unwrap();
        embedder.embed(&texts).unwrap();
        assert_eq!(embedder.device(), Device::Cuda);
        assert_eq!(*calls.lock().unwrap(), [Device::Cuda]);
    }

    #[test]
    fn a_cuda_failure_falls_back_to_the_cpu() {
        let (mut embedder, calls) = fake_embedder(Some(Device::Cuda));
        embedder.embed(&["a note".to_string()]).unwrap();
        assert_eq!(embedder.device(), Device::Cpu);
        assert!(embedder.failed.is_some());
        assert_eq!(*calls.lock().unwrap(), [Device::Cuda, Device::Cpu]);
    }

    #[test]
    fn a_runner_that_drops_a_vector_is_an_error() {
        let texts = mixed_texts();
        let result = embed_bucketed(
            &texts,
            CPU_BATCH,
            || false,
            |batch| {
                let mut v = masked_model(batch);
                v.pop();
                Ok(v)
            },
        );
        assert!(result.is_err());
    }

    #[test]
    #[ignore = "downloads EmbeddingGemma-300M"]
    fn live_a_text_alone_equals_the_text_inside_a_mixed_batch() {
        let texts: Vec<String> = [
            "short",
            "a medium note about the deploy of the brain server on a remote host",
            &"a long chunk of session text about embeddings and padding. ".repeat(40),
            "outro texto curto em português",
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        let mut embedder = GemmaEmbedder::new(Device::Cpu, 0);
        let batched = embedder.embed(&texts).unwrap();
        for (text, vector) in texts.iter().zip(&batched) {
            let alone = embedder.embed(slice::from_ref(text)).unwrap();
            assert!(
                int8_within(&alone[0], vector, DEVICE_TOLERANCE),
                "the vector of {text:.20} moved with its batch"
            );
        }
    }

    #[test]
    #[ignore = "downloads EmbeddingGemma-300M, prints chunks per second on the CPU"]
    fn live_chunks_per_second_one_by_one_and_bucketed() {
        let texts: Vec<String> = (0..64)
            .map(|i| "word ".repeat([4, 20, 60, 200, 450][i % 5] + i))
            .collect();
        let mut embedder = GemmaEmbedder::new(Device::Cpu, 0);
        embedder.embed(&texts[..1]).unwrap();
        let rate = |chunks: u32, took: Duration| f64::from(chunks) / took.as_secs_f64();
        let started = Instant::now();
        for text in &texts {
            embedder.embed(slice::from_ref(text)).unwrap();
        }
        println!("one by one: {:.2} chunks/s", rate(64, started.elapsed()));
        let started = Instant::now();
        for group in texts.chunks(8) {
            embedder.embed(group).unwrap();
        }
        println!(
            "groups of 8, bucketed: {:.2} chunks/s",
            rate(64, started.elapsed())
        );
    }

    #[test]
    fn a_stop_during_a_long_group_ends_it_before_the_next_bucket() {
        let texts = mixed_texts();
        assert!(length_buckets(&texts, CPU_BATCH).len() > 2);
        let stop = AtomicBool::new(false);
        let mut runs = 0;
        let result = embed_bucketed(
            &texts,
            CPU_BATCH,
            || stop.load(Ordering::Relaxed),
            |batch| {
                runs += 1;
                stop.store(true, Ordering::Relaxed);
                Ok(masked_model(batch))
            },
        );
        assert!(result.is_err());
        assert_eq!(runs, 1);
    }

    #[test]
    fn a_bound_stop_ends_an_embed_before_it_loads_the_model() {
        let mut embedder = GemmaEmbedder::new(Device::Cpu, 0);
        embedder.bind_stop(Arc::new(AtomicBool::new(true)));
        let err = embedder.embed(&["text".to_string()]).unwrap_err();
        assert!(embedder.model.is_none());
        assert!(format!("{err:#}").contains("stopped"));
    }

    #[test]
    fn a_rejected_cached_graph_loads_the_stock_graph_and_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let kept = dir.path().join("model_quantized.0.v1.rows.onnx");
        fs::write(&kept, b"damaged").unwrap();
        let graph = kept_graph(&kept, || bail!("must read the kept file")).unwrap();
        let loaded = load_or_stock(
            Ok((graph, kept.clone())),
            |graph| {
                if graph == b"damaged" {
                    bail!("ONNX Runtime rejects the graph");
                }
                Ok("rows")
            },
            || Ok("stock"),
        )
        .unwrap();
        assert_eq!(loaded, "stock");
        assert!(!kept.exists());
        let again = load_or_stock(
            Err::<(Vec<u8>, PathBuf), _>(anyhow::anyhow!("no graph")),
            |_| Ok("rows"),
            || Ok("stock"),
        )
        .unwrap();
        assert_eq!(again, "stock");
    }

    #[test]
    fn a_new_rewriter_version_writes_a_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let original_path = dir.path().join("model_quantized.onnx");
        let original = b"upstream graph";
        let old = kept_path(&original_path, original, 1).unwrap();
        let new = kept_path(&original_path, original, 2).unwrap();
        assert_ne!(old, new);
        assert_eq!(kept_graph(&old, || Ok(b"v1".to_vec())).unwrap(), b"v1");
        assert_eq!(kept_graph(&old, || bail!("kept")).unwrap(), b"v1");
        assert_eq!(kept_graph(&new, || Ok(b"v2".to_vec())).unwrap(), b"v2");
        assert!(old.exists() && new.exists());
    }

    #[test]
    fn prompts_match_the_model_card() {
        assert_eq!(document_text("hello"), "title: none | text: hello");
        assert_eq!(
            titled_text("Deploy | notes\n", "hello"),
            "title: Deploy   notes | text: hello"
        );
        assert_eq!(titled_text("  ", "hello"), "title: none | text: hello");
        assert_eq!(
            titled_text(&"x".repeat(200), "hello").len(),
            "title:  | text: hello".len() + 80
        );
        assert_eq!(query_text("hello"), "task: search result | query: hello");
    }

    #[test]
    fn reference_vectors_stay_within_one_count_across_devices() {
        let text = "Português and English share this note";
        let cpu = reference_vector(MODEL_NAME, text, 32, Device::Cpu);
        let gpu = reference_vector(MODEL_NAME, text, 32, Device::Cuda);
        assert!(int8_within(&cpu, &gpu, DEVICE_TOLERANCE));
        assert!(!int8_within(&cpu, &gpu, 0));
        let mut far = cpu.clone();
        for value in &mut far {
            *value = value.saturating_sub(20);
        }
        assert!(!int8_within(&cpu, &far, DEVICE_TOLERANCE));
    }

    #[test]
    fn quantize_absorbs_provider_noise() {
        let cpu = [0.2_f32, -0.1, 0.05, 0.4, 0.0, -0.3];
        let mut gpu = cpu;
        gpu[0] += 1e-5;
        gpu[2] -= 1e-5;
        assert!(int8_within(
            &quantize(&cpu),
            &quantize(&gpu),
            DEVICE_TOLERANCE
        ));
        assert_eq!(quantize(&cpu), quantize(&cpu));
    }

    #[test]
    fn training_mode_unloads_the_gpu_model() {
        let mut embedder = GemmaEmbedder::new(Device::Cuda, 0);
        assert_eq!(embedder.device(), Device::Cuda);
        embedder.set_mode(Mode::Training);
        assert_eq!(embedder.device(), Device::Cpu);
        assert!(embedder.model.is_none());
        embedder.set_mode(Mode::Free);
        assert_eq!(embedder.device(), Device::Cuda);
        let mut cpu_only = GemmaEmbedder::new(Device::Cpu, 0);
        cpu_only.set_mode(Mode::Training);
        assert_eq!(cpu_only.device(), Device::Cpu);
    }

    #[test]
    fn a_failed_cuda_load_stays_on_the_cpu_for_the_quiet_window() {
        let mut embedder = GemmaEmbedder::new(Device::Cuda, 0);
        embedder.quiet = BLOCKED;
        embedder.failed = Some(Instant::now());
        embedder.device = Device::Cpu;
        embedder.set_mode(Mode::Free);
        assert_eq!(embedder.device(), Device::Cpu);
        assert_eq!(embedder.preferred(), Device::Cuda);
        embedder.failed = Instant::now().checked_sub(embedder.quiet);
        embedder.set_mode(Mode::Free);
        assert_eq!(embedder.device(), Device::Cuda);
    }

    #[test]
    #[ignore = "downloads EmbeddingGemma-300M, needs a CUDA card, run on the CUDA host with: cargo test --release --features cuda -- --ignored --nocapture live_same_text_on_cpu_and_gpu"]
    fn live_same_text_on_cpu_and_gpu() {
        let windows: Vec<String> = (0..512)
            .map(|n| {
                format!(
                    "{n} {}",
                    "The writer embeds each chunk of a note before it commits the vector. "
                        .repeat(22)
                )
            })
            .collect();
        let mut cpu = GemmaEmbedder::new(Device::Cpu, 0);
        let mut gpu =
            GemmaEmbedder::new(Device::Cuda, Gpu::default().embed_bytes()).with_cuda_batch(16);
        let mut widest = 0;
        for (left, right) in cpu
            .embed(&windows)
            .unwrap()
            .iter()
            .zip(&gpu.embed(&windows).unwrap())
        {
            assert_eq!(left.len(), usize::try_from(MODEL_DIM).unwrap());
            let diff = left
                .iter()
                .zip(right)
                .map(|(a, b)| (i32::from(*a) - i32::from(*b)).abs())
                .max()
                .unwrap_or(0);
            widest = widest.max(diff);
        }
        assert_eq!(
            gpu.device(),
            Device::Cuda,
            "the CUDA embedder fell back to the CPU"
        );
        println!("largest cpu against cuda difference: {widest} of {DEVICE_TOLERANCE} allowed");
        assert!(
            widest <= DEVICE_TOLERANCE,
            "cpu and gpu differ by {widest}, past {DEVICE_TOLERANCE}"
        );
    }

    /// Resident memory of this process now, in bytes
    fn resident_bytes() -> Option<u64> {
        #[cfg(target_os = "linux")]
        {
            let statm = fs::read_to_string("/proc/self/statm").ok()?;
            let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
            // SAFETY: sysconf takes no pointer
            let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
            Some(pages * page)
        }
        #[cfg(target_os = "macos")]
        {
            let mut info = MaybeUninit::<libc::proc_taskinfo>::zeroed();
            let size = i32::try_from(mem::size_of::<libc::proc_taskinfo>()).ok()?;
            // SAFETY: info is a zeroed buffer of exactly `size` bytes
            let got = unsafe {
                libc::proc_pidinfo(
                    i32::try_from(process::id()).ok()?,
                    libc::PROC_PIDTASKINFO,
                    0,
                    info.as_mut_ptr().cast(),
                    size,
                )
            };
            // SAFETY: proc_pidinfo filled the whole struct when it returned its size
            (got == size).then(|| unsafe { info.assume_init() }.pti_resident_size)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            None
        }
    }

    /// Runs `work` and returns how far the resident memory rose above its start, at the highest
    /// point a 1 ms sampler saw
    fn peak_rise<T>(work: impl FnOnce() -> T) -> (T, u64) {
        struct Stop(Arc<AtomicBool>);
        impl Drop for Stop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let start = resident_bytes().expect("resident memory is readable on this platform");
        let stop = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(AtomicU64::new(start));
        let sampler = {
            let (stop, peak) = (Arc::clone(&stop), Arc::clone(&peak));
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if let Some(now) = resident_bytes() {
                        peak.fetch_max(now, Ordering::Relaxed);
                    }
                    thread::sleep(Duration::from_millis(1));
                }
            })
        };
        let guard = Stop(stop);
        let out = work();
        drop(guard);
        sampler.join().expect("sampler thread");
        let rise = peak.load(Ordering::Relaxed).saturating_sub(start);
        (out, rise)
    }

    fn lookup_texts() -> Vec<String> {
        [
            "short",
            "a medium note about the deploy of the brain server on a remote host",
            "outro texto curto em português com acentuação, ç e ã",
            &"a long chunk of session text about embeddings and padding. ".repeat(30),
        ]
        .iter()
        .map(|text| document_text(text))
        .collect()
    }

    #[test]
    #[ignore = "downloads EmbeddingGemma-300M"]
    fn live_the_row_lookup_graph_gives_the_stock_vectors() {
        let texts = lookup_texts();
        let stock = load_stock(Device::Cpu, 0)
            .unwrap()
            .embed(&texts, None)
            .unwrap();
        let rows = load_gemma(Device::Cpu, 0)
            .unwrap()
            .embed(&texts, None)
            .unwrap();
        for (left, right) in stock.iter().zip(&rows) {
            let widest = left
                .iter()
                .zip(right)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0, f32::max);
            assert!(widest < 1e-4, "float vectors differ by {widest}");
            assert!(
                int8_within(&quantize(left), &quantize(right), 0),
                "int8 vectors differ"
            );
        }
    }

    const BATCH_PEAK_LIMIT: u64 = 300 << 20;

    /// A batch of short texts, so the token table is the one large allocation. The activations of
    /// a full batch of 8 texts of 480 tokens rise by about 4.5 GB on the ONNX Runtime CPU arena
    /// with either graph, which this change does not touch
    #[test]
    #[ignore = "downloads EmbeddingGemma-300M, reads the resident memory of the process"]
    fn live_one_cpu_batch_stays_under_300_mb() {
        let texts: Vec<String> = ["short", "another short text"]
            .iter()
            .map(|text| document_text(text))
            .collect();
        let mut rows = load_gemma(Device::Cpu, 0).unwrap();
        let (_, rows_rise) = peak_rise(|| rows.embed(&texts, None).unwrap());
        drop(rows);
        trim_heap();
        let mut stock = load_stock(Device::Cpu, 0).unwrap();
        let (_, stock_rise) = peak_rise(|| stock.embed(&texts, None).unwrap());
        eprintln!(
            "first batch, resident rise: row lookup {} MB, stock {} MB",
            rows_rise >> 20,
            stock_rise >> 20
        );
        assert!(rows_rise < BATCH_PEAK_LIMIT, "{} MB", rows_rise >> 20);
        assert!(
            stock_rise > BATCH_PEAK_LIMIT,
            "the stock graph no longer builds the table, {} MB",
            stock_rise >> 20
        );
    }
}
