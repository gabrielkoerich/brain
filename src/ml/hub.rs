use std::collections::BTreeSet;
use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use anyhow::{Context as _, Result};
use hf_hub::Cache;
use hf_hub::api::Progress;
use hf_hub::api::sync::{Api, ApiBuilder, ApiRepo};

/// Where fastembed keeps downloaded models
pub fn cache_dir() -> PathBuf {
    env::var_os("FASTEMBED_CACHE_DIR")
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| PathBuf::from(".fastembed_cache"), PathBuf::from)
}

pub(crate) fn hub() -> Result<Api> {
    ApiBuilder::new()
        .with_cache_dir(cache_dir())
        .with_progress(false)
        .build()
        .context("open the model hub")
}

/// Files this process logged a download of, so a load that retries logs each one once
static LOGGED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/**
 * A model file from the cache, or downloaded from `repo` (the hub repo `repo_id`) with a line on
 * stderr as it starts and one as it ends. `brain models fetch` and a server that loads a model with
 * no cache both come through here. A failed download returns its error to the caller to log
 **/
pub(crate) fn hub_get(repo: &ApiRepo, repo_id: &str, file: &str) -> Result<PathBuf> {
    if let Some(path) = Cache::new(cache_dir()).model(repo_id.to_string()).get(file) {
        return Ok(path);
    }

    let name = format!("{repo_id} {file}");
    let out: Box<dyn Write> = if first_fetch(&name) {
        Box::new(io::stderr())
    } else {
        Box::new(io::sink())
    };
    repo.download_with_progress(file, Lines::new(out, name))
        .with_context(|| format!("fetch {repo_id} {file}"))
}

/// Whether this process has not yet logged a download of `name`
fn first_fetch(name: &str) -> bool {
    LOGGED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(name.to_string())
}

/// One line when a download starts, with its size, and one when it ends, so a log reads in order
struct Lines<W: Write> {
    out: W,
    name: String,
    started: Instant,
}

impl<W: Write> Lines<W> {
    fn new(out: W, name: String) -> Self {
        Self {
            out,
            name,
            started: Instant::now(),
        }
    }
}

impl<W: Write> Progress for Lines<W> {
    fn init(&mut self, size: usize, _filename: &str) {
        self.started = Instant::now();
        let _ = if size == 0 {
            writeln!(self.out, "models: fetch {}", self.name)
        } else {
            writeln!(self.out, "models: fetch {}, {}", self.name, megabytes(size))
        };
    }

    fn update(&mut self, _size: usize) {}

    fn finish(&mut self) {
        let _ = writeln!(
            self.out,
            "models: fetched {} in {:.1} s",
            self.name,
            self.started.elapsed().as_secs_f64()
        );
    }
}

/// A size in MB, as the hub shows it
fn megabytes(bytes: usize) -> String {
    let mb = bytes / 1_000_000;
    if mb == 0 {
        format!("{bytes} bytes")
    } else {
        format!("{mb} MB")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_load_that_retries_a_download_logs_it_once() {
        let name = "repo/model a-file-only-this-test-fetches.onnx";
        assert!(first_fetch(name));
        assert!(!first_fetch(name));
    }

    #[test]
    fn a_download_prints_a_line_with_its_size_as_it_starts_and_one_as_it_ends() {
        let mut out = Vec::new();
        let mut lines = Lines::new(&mut out, "repo/model onnx/model.onnx".into());
        lines.init(279_731_253, "onnx/model.onnx");
        lines.update(4096);
        lines.finish();
        let mut unsized_file = Lines::new(&mut out, "repo/model config.json".into());
        unsized_file.init(0, "config.json");
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert_eq!(lines[0], "models: fetch repo/model onnx/model.onnx, 279 MB");
        assert!(
            lines[1].starts_with("models: fetched repo/model onnx/model.onnx in "),
            "{text}"
        );
        assert_eq!(lines[2], "models: fetch repo/model config.json");
    }
}
