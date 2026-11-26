use std::io::{self, Write};
use std::path::{self, Path};
use std::time::{Duration, Instant};
use std::{env, slice};

use anyhow::{Context as _, Result, bail};

use crate::config::{Gpu, JINA_REPO, RerankModel};
use crate::ml::device::Device;
use crate::ml::embed::{self, Embedder as _};
use crate::ml::gpu::Probe;
use crate::ml::hub::{cache_dir, hub, hub_get};
use crate::ml::jail;
use crate::ml::rerank::{self, Reranker as _};

/// The files that load a model with the hub's tokenizer set
const TOKENIZER_FILES: [&str; 4] = [
    "tokenizer.json",
    "config.json",
    "special_tokens_map.json",
    "tokenizer_config.json",
];

/**
 * Every hub file either model loads on `device`, as (repo, file). CUDA adds the fp16 reranker to
 * the int8 one, which a failed CUDA load falls back to
 **/
fn model_files(device: Device) -> Vec<(&'static str, &'static str)> {
    let embedder = [embed::GEMMA_FILE, embed::GEMMA_DATA]
        .into_iter()
        .chain(TOKENIZER_FILES)
        .map(|file| (embed::GEMMA_REPO, file));
    let onnx = match device {
        Device::Cuda => vec![
            rerank::model_file(Device::Cuda),
            rerank::model_file(Device::Cpu),
        ],
        Device::Cpu => vec![rerank::model_file(Device::Cpu)],
    };
    let reranker = onnx
        .into_iter()
        .chain(TOKENIZER_FILES)
        .map(|file| (JINA_REPO, file));
    embedder.chain(reranker).collect()
}

/**
 * Downloads every file both models load on `device`, with no session built. CUDA covers the CPU
 * too. A server that later starts on CUDA fetches the fp16 file it lacks
 **/
pub fn fetch(out: &mut impl Write, device: Device) -> Result<()> {
    let api = hub()?;
    fetch_files(out, &model_files(device), |repo, file| {
        hub_get(&api.model(repo.to_string()), repo, file).map(drop)
    })
}

/**
 * Downloads the files each hub reranker loads on either device, and the external data file beside
 * each ONNX file when the repo has one, so the child bench needs no network
 **/
fn fetch_rerankers(out: &mut impl Write, models: &[RerankModel]) -> Result<()> {
    let files: Vec<(&str, &str)> = models.iter().flat_map(hub_files).collect();
    if files.is_empty() {
        return Ok(());
    }

    let api = hub()?;
    fetch_files(out, &files, |repo, file| {
        hub_get(&api.model(repo.to_string()), repo, file).map(drop)
    })?;
    for (repo, file) in files
        .iter()
        .filter(|(_, file)| !TOKENIZER_FILES.contains(file))
    {
        // Most exports hold the weights inside the ONNX file, so a missing data file is no error
        let data = format!("{file}_data");
        if api.model((*repo).to_string()).get(&data).is_ok() {
            writeln!(out, "{repo}\t{data}")?;
        }
    }
    Ok(())
}

/// Prints `repo file` for each file that is in the cache, tries every file and names each missing one
fn fetch_files(
    out: &mut impl Write,
    files: &[(&str, &str)],
    get: impl Fn(&str, &str) -> Result<()>,
) -> Result<()> {
    let mut missing = Vec::new();
    for &(repo, file) in files {
        match get(repo, file) {
            Ok(()) => writeln!(out, "{repo}\t{file}")?,
            Err(err) => {
                eprintln!("{repo} {file}: {err:#}");
                missing.push(format!("{repo} {file}"));
            }
        }
    }
    if !missing.is_empty() {
        bail!("missing {}", missing.join(", "));
    }
    Ok(())
}

/// The hub files `model` loads on either device, none for a folder
fn hub_files(model: &RerankModel) -> Vec<(&str, &str)> {
    let RerankModel::Hub { repo, file } = model else {
        return Vec::new();
    };
    let onnx: Vec<&str> = file.as_deref().map_or_else(
        || {
            vec![
                rerank::model_file(Device::Cuda),
                rerank::model_file(Device::Cpu),
            ]
        },
        |file| vec![file],
    );
    onnx.into_iter()
        .chain(TOKENIZER_FILES)
        .map(|file| (repo.as_str(), file))
        .collect()
}

/// The default reranker, then each `--rerank` model once, in the order given
fn rerank_models(specs: &[String]) -> Result<Vec<RerankModel>> {
    let mut models = vec![RerankModel::built_in()];
    for spec in specs {
        let model = RerankModel::parse(spec)?;
        if !models.contains(&model) {
            models.push(model);
        }
    }
    Ok(models)
}

/// The arguments of the child brain `bench_sandboxed` starts
fn child_args(vram_mb: Option<u64>, models: &[RerankModel]) -> Vec<String> {
    let mut args: Vec<String> = ["models", "bench", "--in-sandbox"]
        .map(String::from)
        .to_vec();
    if let Some(vram_mb) = vram_mb {
        args.extend(["--vram-mb".to_string(), vram_mb.to_string()]);
    }

    for model in models.iter().skip(1) {
        args.extend(["--rerank".to_string(), model.spec()]);
    }

    args
}

/**
 * Fetches each hub reranker, then runs `bench` in a child brain under the sandbox: the model cache
 * read-only, the temp dirs writable, no network. bwrap gives the child a fresh `/dev`, so the policy
 * binds the NVIDIA nodes into it and a Linux host with a card benches CUDA too
 **/
pub fn bench_sandboxed(
    vram_mb: Option<u64>,
    rerank: &[String],
    detected: Result<sandbox_jail::Backend, sandbox_jail::Error>,
) -> Result<()> {
    let backend = jail::refuse("brain models bench", detected)?;
    let models = rerank_models(rerank)?;
    fetch_rerankers(&mut io::sink(), &models)?;
    let exe = env::current_exe().context("find the brain binary")?;
    let cache = path::absolute(cache_dir()).context("resolve the model cache")?;
    let policy = jail::bench_policy(&jail::home()?, Path::new("/dev"));
    let mut cmd = jail::command_with_devices(backend, policy, &exe, &[])?;
    cmd.args(child_args(vram_mb, &models))
        .env("FASTEMBED_CACHE_DIR", &cache);

    let status = cmd.status().context("start the sandboxed bench")?;
    if !status.success() {
        bail!("the sandboxed bench failed: {status}");
    }

    Ok(())
}

/// `bench` in the child `bench_sandboxed` starts, which refuses when `home` is writable, so a hand run never skips the sandbox
pub fn bench_in_sandbox(
    out: &mut impl Write,
    vram_mb: Option<u64>,
    rerank: &[String],
    home: &Path,
) -> Result<()> {
    if tempfile::tempfile_in(home).is_ok() {
        bail!(
            "brain models bench --in-sandbox runs only in the sandbox brain models bench starts, and {} is writable",
            home.display()
        );
    }

    bench(out, vram_mb, &rerank_models(rerank)?)
}

/**
 * Times both models on each device this host has, for the batch and arena settings.
 * `vram_mb` is the card's use after the loads less its use before, so another GPU user skews it.
 * With `ORT_LOG=verbose` ONNX Runtime also logs the provider each node runs on
 **/
pub fn bench(out: &mut impl Write, vram_mb: Option<u64>, rerankers: &[RerankModel]) -> Result<()> {
    let mut gpu = Gpu::default();
    if let Some(vram_mb) = vram_mb {
        gpu.vram_mb = vram_mb;
    }

    let mut probe = Probe::default();
    let mut devices = vec![Device::Cpu];
    let devices_have_cuda = Device::auto() == Device::Cuda;
    if devices_have_cuda {
        devices.push(Device::Cuda);
    }
    // About 300 tokens, longer than a rerank window
    let text = "The writer embeds each chunk of a note before it commits the vector. ".repeat(20);
    writeln!(
        out,
        "device\tran_on\tchunks_per_sec\tquery_p50_ms\tquery_p95_ms\trerank_p50_ms\trerank_p95_ms\tvram_mb"
    )?;
    for &device in &devices {
        let before = probe.read_used_mb();
        let mut embedder =
            embed::GemmaEmbedder::new(device, gpu.embed_bytes()).with_cuda_batch(gpu.embed_batch);
        embedder.embed(slice::from_ref(&text))?;
        let batch = vec![text.clone(); 64];
        let started = Instant::now();
        for _ in 0..4 {
            embedder.embed(&batch)?;
        }
        let rate = 256.0 / started.elapsed().as_secs_f64().max(1e-6);
        let query = timed(50, || {
            embedder.embed_query("how do we deploy brain").map(drop)
        })?;
        let mut reranker =
            rerank::ModelReranker::new(RerankModel::built_in(), device, gpu.rerank_bytes());
        let docs =
            vec![rerank::match_window(&text, "deploy", rerank::WINDOW_TOKENS); rerank::TOP_N];
        // A CUDA rerank that runs out of arena is a row to record, so the bench goes on
        let rerank = reranker
            .score("deploy", &docs)
            .and_then(|_| timed(20, || reranker.score("deploy", &docs).map(drop)))
            .map_or_else(
                |err| {
                    eprintln!("rerank on {device:?}: {err:#}");
                    ("-".to_string(), "-".to_string())
                },
                |(p50, p95)| (p50.to_string(), p95.to_string()),
            );
        let vram = probe.read_used_mb().zip(before).map_or_else(
            || "-".to_string(),
            |(after, before)| after.saturating_sub(before).to_string(),
        );
        writeln!(
            out,
            "{device:?}\t{:?}\t{rate:.1}\t{}\t{}\t{}\t{}\t{vram}",
            embedder.device(),
            query.0,
            query.1,
            rerank.0,
            rerank.1,
        )?;
    }
    let bytes = gpu.rerank_bytes();
    let docs = search_windows();
    bench_rerankers(
        out,
        &devices,
        rerankers,
        || probe.read_used_mb(),
        |model, device| {
            let mut loaded = rerank::load(model, device, bytes)?;
            let docs = &docs;
            Ok(Box::new(move || {
                let docs: Vec<&str> = docs.iter().map(String::as_str).collect();
                loaded
                    .rerank("deploy", &docs, false, None)
                    .map(drop)
                    .map_err(Into::into)
            }))
        },
    )?;
    if devices_have_cuda {
        bench_embed_batches(out, &gpu, &mut probe)?;
        bench_rerank_files(out, gpu.rerank_bytes())?;
    }
    Ok(())
}

/// What search sends the reranker: `TOP_N` windows of `WINDOW_TOKENS` around the match
fn search_windows() -> Vec<String> {
    let sentence = "The writer embeds each chunk of a note before it commits the vector. ";
    (0..rerank::TOP_N)
        .map(|n| {
            let text = format!("{n} {}", sentence.repeat(20));
            rerank::match_window(&text, "deploy", rerank::WINDOW_TOKENS)
        })
        .collect()
}

/// One loaded reranker, which scores the search windows once per call
type Rerank<'docs> = Box<dyn FnMut() -> Result<()> + 'docs>;

/**
 * For each reranker on each device: the load, the first rerank, the card's use after both less its
 * use before, and the p50 and p95 of 20 more. The first table already made the CUDA context, so the
 * card's use counts the weights and the arena alone. A model that fails is a row of `-`
 **/
fn bench_rerankers<'docs>(
    out: &mut impl Write,
    devices: &[Device],
    models: &[RerankModel],
    mut used_mb: impl FnMut() -> Option<u64>,
    mut load: impl FnMut(&RerankModel, Device) -> Result<Rerank<'docs>>,
) -> Result<()> {
    writeln!(
        out,
        "reranker\tdevice\tfile\tload_ms\tfirst_ms\tvram_mb\trerank_p50_ms\trerank_p95_ms"
    )?;
    for model in models {
        for &device in devices {
            let before = used_mb();
            let started = Instant::now();
            let row = load(model, device).and_then(|mut rerank| {
                let load_ms = started.elapsed().as_millis();
                let first = Instant::now();
                rerank()?;
                let first_ms = first.elapsed().as_millis();
                let vram = used_mb().zip(before).map_or_else(
                    || "-".to_string(),
                    |(after, before)| after.saturating_sub(before).to_string(),
                );
                let (p50, p95) = timed(20, &mut rerank)?;
                Ok(format!("{load_ms}\t{first_ms}\t{vram}\t{p50}\t{p95}"))
            });
            let row = row.unwrap_or_else(|err| {
                eprintln!("rerank {} on {device:?}: {err:#}", model.spec());
                "-\t-\t-\t-\t-".to_string()
            });
            writeln!(
                out,
                "{}\t{device:?}\t{}\t{row}",
                model.spec(),
                rerank::file_of(model, device)
            )?;
        }
    }
    Ok(())
}

/// The batch sizes `bench_embed_batches` times
const BENCH_BATCHES: [usize; 4] = [8, 16, 32, 64];
/// Windows the batch bench embeds at each size
const BENCH_WINDOWS: u32 = 512;

/**
 * Embeds the same 512 windows of about 330 tokens on CUDA at each batch size and prints chunks per
 * second and the card's use after the run, from a fresh load per size. A size the arena cannot hold
 * falls back to the CPU, and `ran_on` shows it
 **/
fn bench_embed_batches(out: &mut impl Write, gpu: &Gpu, probe: &mut Probe) -> Result<()> {
    let sentence = "The writer embeds each chunk of a note before it commits the vector. ";
    let windows: Vec<String> = (0..BENCH_WINDOWS)
        .map(|n| format!("{n} {}", sentence.repeat(22)))
        .collect();
    writeln!(out, "embed_batch\tran_on\tchunks_per_sec\tvram_mb")?;
    for batch in BENCH_BATCHES {
        let before = probe.read_used_mb();
        let mut embedder =
            embed::GemmaEmbedder::new(Device::Cuda, gpu.embed_bytes()).with_cuda_batch(batch);
        embedder.embed(&windows[..batch])?;
        let started = Instant::now();
        embedder.embed(&windows)?;
        let rate = f64::from(BENCH_WINDOWS) / started.elapsed().as_secs_f64().max(1e-6);
        let vram = probe.read_used_mb().zip(before).map_or_else(
            || "-".to_string(),
            |(after, before)| after.saturating_sub(before).to_string(),
        );
        writeln!(out, "{batch}\t{:?}\t{rate:.1}\t{vram}", embedder.device())?;
    }
    writeln!(
        out,
        "configured\t{}\t\t(embed_batch {} capped by the arena)",
        gpu.embed_group(),
        gpu.embed_batch
    )?;
    Ok(())
}

/// Times a 20-doc rerank of 128-token windows on CUDA for each ONNX file of the reranker
fn bench_rerank_files(out: &mut impl Write, rerank_bytes: usize) -> Result<()> {
    let text = "The writer embeds each chunk of a note before it commits the vector. ".repeat(20);
    let window = rerank::match_window(&text, "deploy", rerank::WINDOW_TOKENS);
    let docs = vec![window; rerank::TOP_N];
    writeln!(out, "rerank_file\trerank_p50_ms\trerank_p95_ms")?;
    for file in [rerank::JINA_FP32_FILE, rerank::JINA_FP16_FILE] {
        let row = rerank::load_jina_file(file, Device::Cuda, rerank_bytes).and_then(|mut model| {
            let docs: Vec<&str> = docs.iter().map(String::as_str).collect();
            model.rerank("deploy", &docs, false, None)?;
            timed(20, || {
                model
                    .rerank("deploy", &docs, false, None)
                    .map(drop)
                    .map_err(Into::into)
            })
        });
        match row {
            Ok((p50, p95)) => writeln!(out, "{file}\t{p50}\t{p95}")?,
            Err(err) => {
                eprintln!("rerank {file} on cuda: {err:#}");
                writeln!(out, "{file}\t-\t-")?;
            }
        }
    }
    Ok(())
}

/// The p50 and p95 of `runs` calls, in milliseconds
fn timed(runs: usize, mut call: impl FnMut() -> Result<()>) -> Result<(u128, u128)> {
    let mut took: Vec<Duration> = Vec::with_capacity(runs);
    for _ in 0..runs {
        let started = Instant::now();
        call()?;
        took.push(started.elapsed());
    }
    took.sort_unstable();
    let at = |share: usize| {
        took.get((took.len() * share / 100).min(took.len().saturating_sub(1)))
            .map_or(0, Duration::as_millis)
    };
    Ok((at(50), at(95)))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::config::Gpu;
    use crate::text::chunk;

    #[test]
    #[ignore = "benchmark, needs a CUDA card, run with: cargo test --release -- --ignored rerank_fp32_against_fp16"]
    fn rerank_fp32_against_fp16() {
        let mut out = Vec::new();
        bench_rerank_files(&mut out, Gpu::default().rerank_bytes()).unwrap();
        println!("{}", String::from_utf8(out).unwrap());
    }

    #[test]
    fn the_sandboxed_child_refuses_outside_the_sandbox() {
        let home = tempfile::tempdir().unwrap();
        let err = bench_in_sandbox(&mut Vec::new(), None, &[], home.path()).unwrap_err();
        assert!(err.to_string().contains("is writable"), "{err}");
    }

    #[test]
    fn bench_refuses_with_the_cause_when_no_sandbox_starts() {
        let err = bench_sandboxed(None, &[], Err(sandbox_jail::Error::Nested)).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("brain models bench runs only in a sandbox"),
            "{text}"
        );
        assert!(
            text.contains("cannot start a sandbox inside another one"),
            "{text}"
        );
        let missing = sandbox_jail::Error::Unavailable("bubblewrap is missing".into());
        let err = bench_sandboxed(None, &[], Err(missing)).unwrap_err();
        assert!(err.to_string().contains("bubblewrap is missing"), "{err}");
    }

    #[test]
    fn a_reranker_is_a_hub_repo_or_a_folder_with_an_optional_file() {
        let bge = RerankModel::parse("onnx-community/bge-reranker-v2-m3-ONNX").unwrap();
        assert_eq!(
            bge,
            RerankModel::Hub {
                repo: "onnx-community/bge-reranker-v2-m3-ONNX".into(),
                file: None
            }
        );
        assert_eq!(rerank::file_of(&bge, Device::Cuda), rerank::JINA_FP16_FILE);
        assert_eq!(rerank::file_of(&bge, Device::Cpu), rerank::JINA_INT8_FILE);
        let fp32 = RerankModel::parse("rozgo/bge-reranker-v2-m3:model.onnx").unwrap();
        assert_eq!(rerank::file_of(&fp32, Device::Cuda), "model.onnx");
        assert_eq!(rerank::file_of(&fp32, Device::Cpu), "model.onnx");

        let dir = tempfile::tempdir().unwrap();
        let spec = format!("{}:onnx/model_int8.onnx", dir.path().display());
        let local = RerankModel::parse(&spec).unwrap();
        assert_eq!(
            local,
            RerankModel::Dir {
                dir: dir.path().to_path_buf(),
                file: Some("onnx/model_int8.onnx".into())
            }
        );
        assert!(hub_files(&local).is_empty(), "a folder is never fetched");

        for model in [&bge, &fp32, &local] {
            assert_eq!(&RerankModel::parse(&model.spec()).unwrap(), model);
        }

        for bad in ["bge-reranker-v2-m3", "a/b/c", "owner/", "owner/name:"] {
            assert!(RerankModel::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_bench_fetches_each_hub_reranker_and_hands_the_child_every_one() {
        let specs = [
            "onnx-community/gte-multilingual-reranker-base".to_string(),
            JINA_REPO.to_string(),
            "onnx-community/gte-multilingual-reranker-base".to_string(),
        ];
        let models = rerank_models(&specs).unwrap();
        assert_eq!(models.len(), 2, "the default one and each other once");
        assert_eq!(models[0], RerankModel::built_in());

        let files = hub_files(&models[1]);
        for file in [
            rerank::JINA_FP16_FILE,
            rerank::JINA_INT8_FILE,
            "tokenizer.json",
            "config.json",
        ] {
            assert!(files.iter().any(|(_, f)| *f == file), "{file}: {files:?}");
        }
        assert!(
            files
                .iter()
                .all(|(repo, _)| *repo == "onnx-community/gte-multilingual-reranker-base")
        );

        let args = child_args(Some(4096), &models);
        assert_eq!(
            args,
            [
                "models",
                "bench",
                "--in-sandbox",
                "--vram-mb",
                "4096",
                "--rerank",
                "onnx-community/gte-multilingual-reranker-base"
            ]
        );
        assert!(rerank_models(&["nope".to_string()]).is_err());
    }

    #[test]
    fn the_rerank_table_has_a_row_per_model_and_device_and_a_failed_load_does_not_stop_it() {
        let models = rerank_models(&["owner/broken".to_string()]).unwrap();
        let calls = RefCell::new(0_usize);
        let mut used = [1000_u64, 1600].into_iter().cycle();
        let mut out = Vec::new();
        bench_rerankers(
            &mut out,
            &[Device::Cpu, Device::Cuda],
            &models,
            || used.next(),
            |model, _device| {
                if model.spec() == "owner/broken" {
                    bail!("no such repo");
                }
                Ok(Box::new(|| {
                    *calls.borrow_mut() += 1;
                    Ok(())
                }))
            },
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        let rows: Vec<Vec<&str>> = text.lines().map(|l| l.split('\t').collect()).collect();
        assert_eq!(rows.len(), 5, "{text}");
        assert_eq!(rows[0][3], "load_ms");
        assert_eq!(rows[1][..3], [JINA_REPO, "Cpu", rerank::JINA_INT8_FILE]);
        assert_eq!(rows[2][..3], [JINA_REPO, "Cuda", rerank::JINA_FP16_FILE]);
        assert_eq!(
            rows[2][5], "600",
            "the card's use after the load less before"
        );
        assert_eq!(rows[4][..2], ["owner/broken", "Cuda"]);
        assert_eq!(rows[4][3..], ["-"; 5]);
        assert_eq!(
            *calls.borrow(),
            2 * 21,
            "a first rerank and 20 timed, per device"
        );
        assert_eq!(search_windows().len(), rerank::TOP_N);
        assert!(
            search_windows()
                .iter()
                .all(|w| chunk::count_tokens(w) == rerank::WINDOW_TOKENS)
        );
    }

    #[test]
    fn fetch_asks_for_every_device_file_and_names_the_missing_one() {
        let files = model_files(Device::Cuda);
        let wanted = |file: &str| files.iter().any(|(_, f)| *f == file);
        assert!(wanted(rerank::JINA_FP16_FILE));
        assert!(wanted(rerank::JINA_INT8_FILE));
        assert!(wanted(embed::GEMMA_FILE));
        assert!(wanted(embed::GEMMA_DATA));
        assert!(wanted("tokenizer.json"));

        let asked = RefCell::new(Vec::new());
        let mut out = Vec::new();
        fetch_files(&mut out, &files, |repo, file| {
            asked
                .borrow_mut()
                .push((repo.to_string(), file.to_string()));
            Ok(())
        })
        .unwrap();
        assert_eq!(asked.borrow().len(), files.len());
        assert_eq!(String::from_utf8(out).unwrap().lines().count(), files.len());

        let mut out = Vec::new();
        let err = fetch_files(&mut out, &files, |repo, file| {
            if repo == JINA_REPO && file == rerank::JINA_FP16_FILE {
                bail!("offline")
            }
            Ok(())
        })
        .unwrap_err();
        assert!(err.to_string().contains(rerank::JINA_FP16_FILE), "{err}");
        assert_eq!(
            String::from_utf8(out).unwrap().lines().count(),
            files.len() - 1
        );
    }

    #[test]
    fn a_host_with_no_cuda_skips_the_gpu_reranker_and_keeps_the_rest() {
        let cpu = model_files(Device::Cpu);
        assert!(!cpu.iter().any(|(_, file)| *file == rerank::JINA_FP16_FILE));
        assert!(cpu.contains(&(JINA_REPO, rerank::JINA_INT8_FILE)));
        assert!(cpu.contains(&(embed::GEMMA_REPO, embed::GEMMA_DATA)));
        assert_eq!(cpu.len() + 1, model_files(Device::Cuda).len());
    }
}
