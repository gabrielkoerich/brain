#[cfg(test)]
use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use fastembed::{
    RerankInitOptions, RerankInitOptionsUserDefined, RerankerModel, TextRerank, TokenizerFiles,
    UserDefinedRerankingModel,
};
use hf_hub::api::sync::ApiBuilder;

use crate::config::{JINA_REPO, RerankModel};
use crate::ml::device::{Device, execution_providers, unload};
use crate::ml::gpu::{Mode, QUIET};
use crate::ml::hub;
use crate::text::chunk;

/// Hits sent to the reranker, in RRF order
pub const TOP_N: usize = 20;
/// Tokens of chunk text around the match, so the model sees the hit not the whole chunk
pub const WINDOW_TOKENS: usize = 128;
/// The model's own cap, in XLM-R tokens. A 128 cl100k window comes to about 190 of them
pub const MAX_LENGTH: usize = 256;
/// Search returns RRF order if the model has not answered by then
pub const BUDGET: Duration = Duration::from_millis(350);

pub trait Reranker: Send {
    fn score(&mut self, query: &str, docs: &[String]) -> Result<Vec<f32>>;
    fn bind_stop(&mut self, _stop: Arc<AtomicBool>) {}
    fn set_mode(&mut self, _mode: Mode) {}
    /// Loads the model before the first search, so that search does not pay for the load
    fn warm(&mut self) {}
    /// False once the model cannot run, so search keeps RRF order without a call or a log line
    fn usable(&self) -> bool {
        true
    }
    /// Whether the model sits in GPU memory now
    fn loaded_on_cuda(&self) -> bool {
        false
    }
    /// What `/health` shows as `rerank`
    fn state(&self) -> &'static str {
        "ready"
    }
    /// What `/health` shows as `rerank_model`, the spec `[search] reranker` takes
    fn model(&self) -> Option<String> {
        None
    }
}

type Load = fn(&RerankModel, Device, usize) -> Result<TextRerank>;

/// The cross-encoder `[search] reranker` names, loaded on the first search or by `warm`
pub struct ModelReranker {
    spec: RerankModel,
    preferred: Device,
    device: Device,
    model: Option<TextRerank>,
    /// The CUDA arena limit
    vram_bytes: usize,
    /// When CUDA last failed. A CPU rerank is far over budget, so search keeps RRF order until the
    /// quiet window passes and CUDA is tried again
    failed: Option<Instant>,
    /// The last failure was a load on the CPU, which has no other device to try
    load_failed: bool,
    quiet: Duration,
    load: Load,
}

impl ModelReranker {
    pub fn new(spec: RerankModel, device: Device, vram_bytes: usize) -> Self {
        Self {
            spec,
            preferred: device,
            device,
            model: None,
            vram_bytes,
            failed: None,
            load_failed: false,
            quiet: QUIET,
            load,
        }
    }

    pub fn device(&self) -> Device {
        self.device
    }

    fn load(&mut self) -> Result<&mut TextRerank> {
        if self.model.is_none() {
            self.model = Some((self.load)(&self.spec, self.device, self.vram_bytes)?);
        }
        self.model.as_mut().context("reranker model did not load")
    }

    fn rank(&mut self, query: &str, docs: &[&str]) -> Result<Vec<fastembed::RerankResult>> {
        Ok(self.load()?.rerank(query, docs, false, None)?)
    }

    /// A model that does not load on the CPU is off for the quiet window, then tried again
    fn cpu_load_failed(&mut self) {
        self.failed = Some(Instant::now());
        self.load_failed = true;
    }
}

impl Reranker for ModelReranker {
    fn score(&mut self, query: &str, docs: &[String]) -> Result<Vec<f32>> {
        if docs.is_empty() {
            return Ok(Vec::new());
        }
        let docs: Vec<&str> = docs.iter().map(String::as_str).collect();
        let ranked = match self.rank(query, &docs) {
            Err(err) if self.device == Device::Cuda => {
                self.failed = Some(Instant::now());
                self.load_failed = false;
                unload(&mut self.model);
                return Err(
                    err.context(format!("rerank on cuda, off for {}s", self.quiet.as_secs()))
                );
            }
            Err(err) if self.model.is_none() => {
                self.cpu_load_failed();
                return Err(err.context(format!(
                    "rerank load on the cpu, off for {}s",
                    self.quiet.as_secs()
                )));
            }
            other => other?,
        };
        self.failed = None;
        let mut out = vec![0.0; docs.len()];
        for hit in ranked {
            let Some(slot) = out.get_mut(hit.index) else {
                bail!("reranker index {} is past {} docs", hit.index, docs.len());
            };
            *slot = sigmoid(hit.score);
        }
        Ok(out)
    }

    fn set_mode(&mut self, mode: Mode) {
        let device = device_for(mode, self.preferred);
        if device != self.device {
            self.device = device;
            unload(&mut self.model);
        }
    }

    fn loaded_on_cuda(&self) -> bool {
        self.device == Device::Cuda && self.model.is_some()
    }

    fn usable(&self) -> bool {
        self.failed.is_none_or(|at| at.elapsed() >= self.quiet)
    }

    fn model(&self) -> Option<String> {
        Some(self.spec.spec())
    }

    fn state(&self) -> &'static str {
        if !self.usable() {
            if self.load_failed {
                "off (load failed)"
            } else {
                "off (cuda failed)"
            }
        } else if self.device == Device::Cuda {
            "cuda"
        } else if self.preferred == Device::Cpu {
            "cpu"
        } else {
            "skipped (gpu busy)"
        }
    }

    fn warm(&mut self) {
        // Search skips the rerank while an ML job holds the card, so a load then is never used
        if self.device != self.preferred {
            return;
        }
        if let Err(err) = self.load() {
            eprintln!("rerank warm: {err:#}");
            if self.device == Device::Cpu {
                self.cpu_load_failed();
            }
        }
    }
}

/// Position-aware blend: trust RRF at the top, the model further down
#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "a rank is far below 2^52, so it converts to f64 exactly"
)]
pub fn blend(rank: usize, rerank_score: f64) -> f64 {
    let rank = rank.max(1);
    let weight = if rank <= 3 {
        0.75
    } else if rank <= 10 {
        0.60
    } else {
        0.40
    };
    weight / rank as f64 + (1.0 - weight) * rerank_score
}

/// `max_tokens` of `text` that start a little before byte `at`, where the caller found the match
pub fn window_at(text: &str, at: usize, max_tokens: usize) -> String {
    let max_tokens = max_tokens.max(1);
    let tokens = chunk::encode_tokens(text);
    if tokens.len() <= max_tokens {
        return text.to_string();
    }
    let center = chunk::count_tokens(text.get(..at).unwrap_or(""));
    let mut start = center.saturating_sub(max_tokens / 4);
    let end = start.saturating_add(max_tokens).min(tokens.len());
    start = end.saturating_sub(max_tokens);
    chunk::decode_tokens(&tokens[start..end]).unwrap_or_else(|| text.to_string())
}

pub fn match_window(text: &str, query: &str, max_tokens: usize) -> String {
    let max_tokens = max_tokens.max(1);
    let tokens = chunk::encode_tokens(text);
    if tokens.len() <= max_tokens {
        return text.to_string();
    }
    let at = first_match(text, query);
    let prefix = text.get(..at).unwrap_or("");
    let center = chunk::count_tokens(prefix);
    let half = max_tokens / 2;
    let mut start = center.saturating_sub(half);
    let mut end = start.saturating_add(max_tokens).min(tokens.len());
    start = end.saturating_sub(max_tokens);
    end = start.saturating_add(max_tokens).min(tokens.len());
    chunk::decode_tokens(&tokens[start..end]).unwrap_or_else(|| text.to_string())
}

fn first_match(text: &str, query: &str) -> usize {
    let lower = text.to_lowercase();
    query
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|term| !term.is_empty())
        .filter_map(|term| lower.find(&term.to_lowercase()))
        .min()
        .filter(|at| text.is_char_boundary(*at))
        .unwrap_or(0)
}

fn sigmoid(value: f32) -> f32 {
    1.0 / (1.0 + (-value).exp())
}

#[cfg(test)]
thread_local! {
    /// The devices `out_of_memory` was asked to load on, on this thread
    pub(crate) static LOADS: RefCell<Vec<Device>> = const { RefCell::new(Vec::new()) };
}

#[cfg(test)]
impl ModelReranker {
    /// A CUDA reranker whose every load runs out of GPU memory
    pub(crate) fn out_of_memory(quiet: Duration) -> Self {
        fn load(_spec: &RerankModel, device: Device, _vram_bytes: usize) -> Result<TextRerank> {
            LOADS.with_borrow_mut(|loads| loads.push(device));
            bail!("CUDA failure 2: out of memory")
        }
        Self {
            quiet,
            load,
            ..Self::new(RerankModel::built_in(), Device::Cuda, 0)
        }
    }
}
/// 1.11 GB. Only the bench loads it, to compare against fp16
pub const JINA_FP32_FILE: &str = "onnx/model.onnx";
/// 557 MB, runs on the tensor cores of a CUDA card
pub const JINA_FP16_FILE: &str = "onnx/model_fp16.onnx";
/// About 280 MB. ONNX Runtime's CUDA provider has no kernels for its dynamic int8 ops, so they fall
/// back to the CPU with a copy each (onnxruntime#20309)
pub const JINA_INT8_FILE: &str = "onnx/model_quantized.onnx";

/// The ONNX file for a device: fp16 on CUDA, int8 on the CPU
pub fn model_file(device: Device) -> &'static str {
    match device {
        Device::Cuda => JINA_FP16_FILE,
        Device::Cpu => JINA_INT8_FILE,
    }
}

/// The ONNX file `model` loads on `device`, its `:file` when the spec names one
pub(crate) fn file_of(model: &RerankModel, device: Device) -> &str {
    let (RerankModel::Hub { file, .. } | RerankModel::Dir { file, .. }) = model;
    file.as_deref().unwrap_or_else(|| model_file(device))
}

/// The one loader, for search and for the bench
pub(crate) fn load(model: &RerankModel, device: Device, vram_bytes: usize) -> Result<TextRerank> {
    let file = file_of(model, device);
    match model {
        RerankModel::Hub { repo, .. } => load_hub_file(repo, file, device, vram_bytes),
        RerankModel::Dir { dir, .. } => load_dir_file(dir, file, device, vram_bytes),
    }
}

pub(crate) fn init_options(device: Device, vram_bytes: usize) -> RerankInitOptionsUserDefined {
    RerankInitOptions::new(RerankerModel::JINARerankerV2BaseMultilingual)
        .with_execution_providers(execution_providers(device, vram_bytes))
        .with_max_length(MAX_LENGTH)
        .into()
}

pub(crate) fn load_jina_file(file: &str, device: Device, vram_bytes: usize) -> Result<TextRerank> {
    load_hub_file(JINA_REPO, file, device, vram_bytes)
}

/// A cross-encoder from the hub cache, `file` beside the four tokenizer files at the repo's root
pub(crate) fn load_hub_file(
    repo_id: &str,
    file: &str,
    device: Device,
    vram_bytes: usize,
) -> Result<TextRerank> {
    let repo = ApiBuilder::new()
        .with_cache_dir(hub::cache_dir())
        .with_progress(false)
        .build()
        .context("open the model hub")?
        .model(repo_id.to_string());
    load_files(
        |name| hub::hub_get(&repo, repo_id, name),
        &format!("{repo_id} {file}"),
        file,
        device,
        vram_bytes,
    )
}

/// A cross-encoder from a folder with the hub's layout, `file` relative to it
pub(crate) fn load_dir_file(
    dir: &Path,
    file: &str,
    device: Device,
    vram_bytes: usize,
) -> Result<TextRerank> {
    load_files(
        |name| Ok(dir.join(name)),
        &dir.join(file).display().to_string(),
        file,
        device,
        vram_bytes,
    )
}

fn load_files(
    get: impl Fn(&str) -> Result<PathBuf>,
    what: &str,
    file: &str,
    device: Device,
    vram_bytes: usize,
) -> Result<TextRerank> {
    let read = |name: &str| -> Result<Vec<u8>> {
        let path = get(name)?;
        fs::read(&path).with_context(|| format!("read {}", path.display()))
    };
    let tokenizer_files = TokenizerFiles {
        tokenizer_file: read("tokenizer.json")?,
        config_file: read("config.json")?,
        special_tokens_map_file: read("special_tokens_map.json")?,
        tokenizer_config_file: read("tokenizer_config.json")?,
    };
    // ONNX Runtime reads an external data file from the model's folder, so a path, never the bytes
    let model = UserDefinedRerankingModel::new(get(file)?, tokenizer_files);
    TextRerank::try_new_from_user_defined(model, init_options(device, vram_bytes))
        .with_context(|| format!("load {what}"))
}

fn device_for(mode: Mode, preferred: Device) -> Device {
    match mode {
        Mode::Free => preferred,
        Mode::Training => Device::Cpu,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::BLOCKED;
    use crate::text::chunk;

    #[test]
    fn blend_weights_trust_rrf_at_the_top_and_the_model_further_down() {
        assert!((blend(1, 0.0) - 0.75).abs() < 1e-12);
        assert!((blend(1, 1.0) - 1.0).abs() < 1e-12);
        assert!((blend(2, 0.3) - (0.75 * 0.5 + 0.25 * 0.3)).abs() < 1e-12);
        assert!((blend(4, 1.0) - (0.60 * 0.25 + 0.40 * 1.0)).abs() < 1e-12);
        assert!((blend(11, 0.8) - (0.40 / 11.0 + 0.60 * 0.8)).abs() < 1e-12);
    }

    #[test]
    fn a_short_chunk_is_the_whole_window() {
        assert_eq!(match_window("café com pão", "café", 300), "café com pão");
    }

    #[test]
    fn the_window_keeps_the_match_and_stays_inside_the_budget() {
        let mut text = "START ".to_string();
        text.push_str(&"xxxx ".repeat(200));
        text.push_str("needle ");
        text.push_str(&"yyyy ".repeat(200));
        text.push_str("END");
        let window = match_window(&text, "needle", 40);
        assert!(window.contains("needle"), "{window}");
        assert!(chunk::count_tokens(&window) <= 40, "{window}");
        assert!(!window.contains("START"), "{window}");
        assert!(!window.contains("END"), "{window}");
    }

    #[test]
    fn cuda_loads_fp16_and_the_cpu_loads_int8() {
        assert_eq!(model_file(Device::Cuda), "onnx/model_fp16.onnx");
        assert_eq!(model_file(Device::Cpu), "onnx/model_quantized.onnx");
    }

    #[test]
    fn every_rerank_window_is_at_most_128_tokens_and_the_model_stops_at_256() {
        assert_eq!(WINDOW_TOKENS, 128);
        let mut text = "START ".to_string();
        text.push_str(&"alpha beta gamma delta ".repeat(300));
        text.push_str("needle ");
        text.push_str(&"epsilon zeta eta theta ".repeat(300));
        for query in ["needle", "absent", ""] {
            let window = match_window(&text, query, WINDOW_TOKENS);
            let tokens = chunk::count_tokens(&window);
            assert!(tokens <= 128, "{query}: {tokens} tokens");
        }
        for device in [Device::Cpu, Device::Cuda] {
            assert_eq!(init_options(device, 0).max_length, 256);
        }
    }

    #[test]
    fn jina_is_the_multilingual_base_model() {
        let info = TextRerank::get_model_info(&RerankerModel::JINARerankerV2BaseMultilingual);
        assert_eq!(info.model_code, "jinaai/jina-reranker-v2-base-multilingual");
        assert_eq!(
            ModelReranker::new(RerankModel::built_in(), Device::Cpu, 0).model(),
            Some("jinaai/jina-reranker-v2-base-multilingual".to_string())
        );
        assert_eq!(TOP_N, 20);
        assert_eq!(WINDOW_TOKENS, 128);
        assert_eq!(BUDGET, Duration::from_millis(350));
    }

    #[test]
    fn training_mode_unloads_the_gpu_model() {
        let mut reranker = ModelReranker::new(RerankModel::built_in(), Device::Cuda, 0);
        assert_eq!(reranker.device(), Device::Cuda);
        reranker.set_mode(Mode::Training);
        assert_eq!(reranker.device(), Device::Cpu);
        assert!(reranker.model.is_none());
        reranker.set_mode(Mode::Free);
        assert_eq!(reranker.device(), Device::Cuda);
        let mut cpu_only = ModelReranker::new(RerankModel::built_in(), Device::Cpu, 0);
        cpu_only.set_mode(Mode::Training);
        assert_eq!(cpu_only.device(), Device::Cpu);
        assert_eq!(device_for(Mode::Training, Device::Cuda), Device::Cpu);
        assert_eq!(device_for(Mode::Free, Device::Cuda), Device::Cuda);
    }

    #[test]
    fn a_failed_cuda_rerank_tries_cuda_again_after_the_quiet_window() {
        let mut reranker = ModelReranker::out_of_memory(BLOCKED);
        assert_eq!(reranker.state(), "cuda");
        let docs = vec!["alpha".to_string()];
        assert!(reranker.score("alpha", &docs).is_err());
        assert!(!reranker.usable());
        assert_eq!(reranker.state(), "off (cuda failed)");
        reranker.failed = Instant::now().checked_sub(reranker.quiet);
        assert!(reranker.usable());
        assert_eq!(reranker.state(), "cuda");
        assert!(reranker.score("alpha", &docs).is_err());
        assert_eq!(
            LOADS.with_borrow(Clone::clone),
            vec![Device::Cuda, Device::Cuda]
        );
    }

    #[test]
    fn a_model_folder_that_does_not_exist_turns_the_cpu_reranker_off_for_the_quiet_window() {
        let dir = tempfile::tempdir().unwrap();
        let spec = RerankModel::parse(&dir.path().join("missing").display().to_string()).unwrap();
        let mut reranker = ModelReranker::new(spec.clone(), Device::Cpu, 0);
        assert_eq!(reranker.model(), Some(spec.spec()));
        assert_eq!(reranker.state(), "cpu");
        reranker.warm();
        assert!(!reranker.usable());
        assert_eq!(reranker.state(), "off (load failed)");
        reranker.failed = Instant::now().checked_sub(reranker.quiet);
        assert!(reranker.usable());
        let err = reranker.score("alpha", &["alpha".to_string()]).unwrap_err();
        assert!(format!("{err:#}").contains("missing"), "{err:#}");
        assert_eq!(reranker.state(), "off (load failed)");
    }

    #[test]
    fn warm_loads_on_cuda_in_free_mode_and_nothing_in_training_mode() {
        let mut free = ModelReranker::out_of_memory(Duration::from_millis(200));
        LOADS.with_borrow_mut(Vec::clear);
        free.warm();
        assert_eq!(LOADS.with_borrow(Clone::clone), vec![Device::Cuda]);

        let mut training = ModelReranker::out_of_memory(Duration::from_millis(200));
        LOADS.with_borrow_mut(Vec::clear);
        training.set_mode(Mode::Training);
        training.warm();
        assert_eq!(LOADS.with_borrow(Clone::clone), Vec::<Device>::new());
    }

    #[test]
    fn sigmoid_maps_logits_to_the_unit_interval() {
        assert!((sigmoid(0.0) - 0.5).abs() < 1e-6);
        assert!(sigmoid(8.0) > 0.99);
        assert!(sigmoid(-8.0) < 0.01);
    }
}
