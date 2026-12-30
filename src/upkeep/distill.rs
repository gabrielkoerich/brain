//! Map step: one model call per session turns the prefiltered raw markdown into JSON learnings

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};
use std::{env, fs};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use ureq::http::Response;

use self::Auth::{AnthropicAuth, OpenaiAuth};
use crate::config::{Config, DistillProvider};
use crate::text::chunk::{count_tokens, take_last_tokens, take_tokens};
use crate::text::entries::Learnings;
use crate::text::marks::{self, strip_marks};
use crate::vault::session::{self, Session};

/// Load-budget size for a distill prompt, in cl100k tokens
pub const PROMPT_TOKENS: usize = 4000;
const COMPLETION_TOKENS: u32 = 1024;
const ANTHROPIC_VERSION: &str = "2023-06-01";
const MARKER: &str = "\n… dropped …\n";

const SYSTEM: &str = "Extract durable learnings from this agent session as JSON with keys decisions, corrections, gotchas, commands, facts, open_threads, goal, state, next. decisions to open_threads are arrays of short strings. facts are about the user. Skip trivia, secrets and one-off task state in those arrays. goal, state and next are one short string each, for the next session in this repo: what the session set out to do, where it stopped, and the next step. Reply with JSON only.";

#[derive(Debug, Clone)]
pub struct Options {
    pub provider: DistillProvider,
    pub model: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub prompt_tokens: usize,
    pub timeout: Duration,
    pub poll_every: Duration,
    /// Anthropic targets under an hour for a batch but allows 24, so the deadline is the 24
    pub poll_deadline: Duration,
    /// A lock file every brain process on the host takes around an Ollama call, so the server
    /// queue and the nightly `brain distill` never send two requests at once
    pub lock: Option<PathBuf>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            provider: DistillProvider::Openai,
            model: "qwen3-vl:4b-instruct".to_string(),
            base_url: "http://localhost:11434".to_string(),
            api_key: None,
            prompt_tokens: PROMPT_TOKENS,
            timeout: Duration::from_secs(120),
            poll_every: Duration::from_secs(30),
            poll_deadline: Duration::from_hours(24),
            lock: None,
        }
    }
}

#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

struct Inner {
    provider: DistillProvider,
    model: String,
    base_url: String,
    api_key: Option<String>,
    prompt_tokens: usize,
    poll_every: Duration,
    poll_deadline: Duration,
    agent: ureq::Agent,
    gate: Mutex<()>,
    lock: Option<PathBuf>,
    busy: AtomicBool,
}

impl Client {
    pub fn new(opts: Options) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(opts.timeout))
            .build()
            .into();
        Self {
            inner: Arc::new(Inner {
                provider: opts.provider,
                model: opts.model,
                base_url: opts.base_url,
                api_key: opts.api_key.filter(|key| !key.is_empty()),
                prompt_tokens: opts.prompt_tokens.max(1),
                poll_every: opts.poll_every,
                poll_deadline: opts.poll_deadline,
                agent,
                gate: Mutex::new(()),
                lock: opts.lock,
                busy: AtomicBool::new(false),
            }),
        }
    }

    pub fn from_config(config: &Config) -> Result<Self> {
        let distill = &config.distill;
        let api_key = match distill.provider {
            DistillProvider::Openai => env::var("OPENAI_API_KEY").ok(),
            DistillProvider::Anthropic | DistillProvider::AnthropicBatch => {
                env::var("ANTHROPIC_API_KEY").ok()
            }
        };
        let client = Self::new(Options {
            provider: distill.provider,
            model: distill.model.clone(),
            base_url: distill.base_url.clone(),
            api_key,
            prompt_tokens: distill.prompt_tokens,
            lock: Some(config.data_dir.join("ollama.lock")),
            ..Options::default()
        });
        if client.needs_key() && client.inner.api_key.is_none() {
            bail!("ANTHROPIC_API_KEY is missing");
        }
        Ok(client)
    }

    /**
     * The client for the server's distill queue. One session must not wait an hour on a batch, so
     * a batch provider sends Messages calls here
     **/
    pub fn for_queue(config: &Config) -> Result<Self> {
        let mut config = config.clone();
        if config.distill.provider == DistillProvider::AnthropicBatch {
            config.distill.provider = DistillProvider::Anthropic;
        }
        Self::from_config(&config)
    }

    /**
     * True when a call may run now. On the Ollama host that is only while the model is already
     * loaded and no other brain process is calling it, so brain never makes Ollama load one. Only a
     * plain `http://` base is probed, since a hosted https gateway may answer 401 or 403 to an
     * unknown path. An endpoint that answers 404 or 405 to the probe is not Ollama and is ready
     **/
    pub fn ready(&self) -> Result<bool> {
        if self.inner.busy.load(Ordering::SeqCst) {
            return Ok(false);
        }

        if self.inner.provider != DistillProvider::Openai {
            return Ok(true);
        }

        if self.host_busy()? {
            return Ok(false);
        }

        let base = self.inner.base_url.trim_end_matches('/');
        if !base.starts_with("http://") {
            return Ok(true);
        }

        let base = base.strip_suffix("/v1").unwrap_or(base);
        let url = format!("{base}/api/ps");
        let mut response = self
            .inner
            .agent
            .get(&url)
            .call()
            .with_context(|| format!("GET {url}"))?;
        // 401 and 403 mean an auth proxy in front of something that may be Ollama, so not ready
        if matches!(response.status().as_u16(), 404 | 405) {
            return Ok(true);
        }
        if !response.status().is_success() {
            return Ok(false);
        }

        let value = read_json(&mut response, &url)?;
        let model = self.inner.model.as_str();
        Ok(value["models"].as_array().is_some_and(|models| {
            models
                .iter()
                .any(|row| row["name"] == json!(model) || row["model"] == json!(model))
        }))
    }

    /// Only a plain `http://` base can be the Ollama host, a hosted gateway never takes the lock
    fn open_host_lock(&self) -> Result<Option<(PathBuf, fs::File)>> {
        let Some(path) = &self.inner.lock else {
            return Ok(None);
        };
        if !self.inner.base_url.starts_with("http://") {
            return Ok(None);
        }

        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .with_context(|| format!("open {}", path.display()))?;
        Ok(Some((path.clone(), file)))
    }

    /// True while another brain process on the host holds the Ollama lock
    fn host_busy(&self) -> Result<bool> {
        let Some((path, file)) = self.open_host_lock()? else {
            return Ok(false);
        };
        match file.try_lock() {
            Ok(()) => Ok(false),
            Err(fs::TryLockError::WouldBlock) => Ok(true),
            Err(fs::TryLockError::Error(err)) => {
                Err(err).with_context(|| format!("lock {}", path.display()))
            }
        }
    }

    /// Waits for the Ollama lock, held until the file drops
    fn hold_host(&self) -> Result<Option<fs::File>> {
        let Some((path, file)) = self.open_host_lock()? else {
            return Ok(None);
        };
        file.lock()
            .with_context(|| format!("lock {}", path.display()))?;
        Ok(Some(file))
    }

    /// Detections on the Ollama host share this model, so a busy flag skips the next call
    pub fn set_busy(&self) {
        self.inner.busy.store(true, Ordering::SeqCst);
    }

    pub fn map_text(&self, text: &str) -> Result<Learnings> {
        let unmarked = strip_marks(text);
        let text = unmarked.text.as_ref();
        let (system, user) = fit_prompt(text, self.inner.prompt_tokens);
        match self.inner.provider {
            DistillProvider::Openai => self.with_m1_gate(|| self.openai_chat(&system, &user)),
            DistillProvider::Anthropic => self.anthropic_messages(&system, &user),
            DistillProvider::AnthropicBatch => {
                let rows = self.anthropic_batch(&[("session".to_string(), text.to_string())])?;
                rows.into_iter()
                    .next()
                    .map(|(_, learnings)| learnings)
                    .context("batch returned no result")
            }
        }
    }

    pub fn map_session(&self, session: &Session, project: &str) -> Result<Learnings> {
        self.map_text(&session::render(session, project))
    }

    pub fn map_many(&self, items: &[(String, String)]) -> Result<Vec<(String, Learnings)>> {
        match self.inner.provider {
            DistillProvider::AnthropicBatch => self.anthropic_batch(items),
            _ => items
                .iter()
                .map(|(id, text)| Ok((id.clone(), self.map_text(text)?)))
                .collect(),
        }
    }

    fn needs_key(&self) -> bool {
        matches!(
            self.inner.provider,
            DistillProvider::Anthropic | DistillProvider::AnthropicBatch
        )
    }

    fn with_m1_gate<T>(&self, send: impl FnOnce() -> Result<T>) -> Result<T> {
        if self.inner.busy.load(Ordering::SeqCst) {
            bail!("detection queue is busy");
        }
        let _gate = self
            .inner
            .gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.inner.busy.load(Ordering::SeqCst) {
            bail!("detection queue is busy");
        }
        let _host = self.hold_host()?;
        send()
    }

    fn openai_chat(&self, system: &str, user: &str) -> Result<Learnings> {
        let url = format!("{}/chat/completions", v1(&self.inner.base_url));
        let body = json!({
            "model": self.inner.model,
            "max_tokens": COMPLETION_TOKENS,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user},
            ],
        });
        let value = self.post_json(&url, OpenaiAuth, &body)?;
        let text = value
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .context("openai response has no message content")?;
        parse_learnings(text)
    }

    fn anthropic_messages(&self, system: &str, user: &str) -> Result<Learnings> {
        let url = format!("{}/messages", v1(&self.inner.base_url));
        let body = anthropic_params(&self.inner.model, system, user);
        let value = self.post_json(&url, AnthropicAuth, &body)?;
        parse_learnings(&anthropic_text(&value)?)
    }

    fn anthropic_batch(&self, items: &[(String, String)]) -> Result<Vec<(String, Learnings)>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }

        let requests: Vec<Value> = items
            .iter()
            .map(|(id, text)| {
                let (system, user) = fit_prompt(text, self.inner.prompt_tokens);
                json!({
                    "custom_id": id,
                    "params": anthropic_params(&self.inner.model, &system, &user),
                })
            })
            .collect();
        let created = self.post_json(
            &format!("{}/messages/batches", v1(&self.inner.base_url)),
            AnthropicAuth,
            &json!({ "requests": requests }),
        )?;
        let batch_id = created
            .get("id")
            .and_then(Value::as_str)
            .context("batch response has no id")?;
        self.wait_batch(batch_id)?;
        let results = self.get_text(&format!(
            "{}/messages/batches/{batch_id}/results",
            v1(&self.inner.base_url)
        ))?;
        parse_batch_results(&results)
    }

    fn wait_batch(&self, id: &str) -> Result<()> {
        let url = format!("{}/messages/batches/{id}", v1(&self.inner.base_url));
        let deadline = Instant::now() + self.inner.poll_deadline;
        loop {
            let value = self.get_json(&url)?;
            let status = value
                .get("processing_status")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            if status == "ended" {
                return Ok(());
            }
            if matches!(status, "canceling" | "canceled" | "expired") {
                bail!("batch {id} {status}");
            }
            if Instant::now() >= deadline {
                bail!(
                    "batch {id} still {status} after {:?}",
                    self.inner.poll_deadline
                );
            }
            let wait = if self.inner.poll_every.is_zero() {
                Duration::from_millis(5)
            } else {
                self.inner.poll_every
            };
            thread::sleep(wait);
        }
    }

    fn post_json(&self, url: &str, auth: Auth, body: &Value) -> Result<Value> {
        let payload = serde_json::to_vec(body)?;
        let mut req = self
            .inner
            .agent
            .post(url)
            .header("content-type", "application/json");
        req = self.authorize(req, auth)?;
        let mut response = req.send(payload).with_context(|| format!("POST {url}"))?;
        read_json(&mut response, url)
    }

    fn get_json(&self, url: &str) -> Result<Value> {
        let text = self.get_text(url)?;
        serde_json::from_str(&text).with_context(|| format!("parse {url}"))
    }

    fn get_text(&self, url: &str) -> Result<String> {
        let mut req = self.inner.agent.get(url);
        req = self.authorize(req, AnthropicAuth)?;
        let mut response = req.call().with_context(|| format!("GET {url}"))?;
        read_body(&mut response, url)
    }

    fn authorize<Any>(
        &self,
        req: ureq::RequestBuilder<Any>,
        auth: Auth,
    ) -> Result<ureq::RequestBuilder<Any>> {
        let secure = key_allowed(&self.inner.base_url);
        match auth {
            // The Ollama host runs it over plain HTTP on the LAN and needs no key at all
            OpenaiAuth => match &self.inner.api_key {
                Some(key) if secure => Ok(req.header("authorization", format!("Bearer {key}"))),
                _ => Ok(req),
            },
            AnthropicAuth => {
                let key = self
                    .inner
                    .api_key
                    .as_deref()
                    .context("ANTHROPIC_API_KEY is missing")?;
                if !secure {
                    bail!(
                        "refusing to send the API key to {} over plain HTTP",
                        self.inner.base_url
                    );
                }
                Ok(req
                    .header("x-api-key", key)
                    .header("anthropic-version", ANTHROPIC_VERSION))
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Auth {
    OpenaiAuth,
    AnthropicAuth,
}

/// System prompt plus a session clipped to the token budget
pub fn fit_prompt(session: &str, budget: usize) -> (String, String) {
    let budget = budget.max(1);
    let system = SYSTEM.to_string();
    let room = budget.saturating_sub(count_tokens(&system));
    let user = fit_session(&marks::without_reviews(session), room);
    (system, user)
}

fn fit_session(text: &str, budget: usize) -> String {
    if budget == 0 {
        return String::new();
    }
    if count_tokens(text) <= budget {
        return text.to_string();
    }

    let marker_tokens = count_tokens(MARKER);
    let keep = budget.saturating_sub(marker_tokens).max(1);
    let head = (keep * 3 / 4).max(1);
    let tail = keep.saturating_sub(head).max(1);
    let out = format!(
        "{}{}{}",
        take_tokens(text, head),
        MARKER,
        take_last_tokens(text, tail)
    );
    if count_tokens(&out) <= budget {
        out
    } else {
        take_tokens(&out, budget)
    }
}

pub fn parse_learnings(text: &str) -> Result<Learnings> {
    let json = json_object(text).context("model reply is not JSON learnings")?;
    serde_json::from_str(json).with_context(|| format!("invalid learnings JSON: {json}"))
}

fn json_object(text: &str) -> Option<&str> {
    let trimmed = strip_fence(text.trim());
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end < start {
        return None;
    }
    Some(&trimmed[start..=end])
}

fn strip_fence(text: &str) -> &str {
    let text = text.trim();
    let Some(rest) = text.strip_prefix("```") else {
        return text;
    };
    let rest = rest.strip_prefix("json").unwrap_or(rest).trim_start();
    rest.strip_suffix("```").unwrap_or(rest).trim()
}

fn anthropic_params(model: &str, system: &str, user: &str) -> Value {
    json!({
        "model": model,
        "max_tokens": COMPLETION_TOKENS,
        "system": system,
        "messages": [{"role": "user", "content": user}],
    })
}

fn anthropic_text(value: &Value) -> Result<String> {
    let blocks = value
        .get("content")
        .and_then(Value::as_array)
        .context("anthropic response has no content")?;
    let mut text = String::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        if let Some(part) = block.get("text").and_then(Value::as_str) {
            text.push_str(part);
        }
    }
    if text.is_empty() {
        bail!("anthropic response has no text");
    }
    Ok(text)
}

fn parse_batch_results(text: &str) -> Result<Vec<(String, Learnings)>> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let row: Value =
            serde_json::from_str(line).with_context(|| format!("batch results line {}", i + 1))?;
        let id = row
            .get("custom_id")
            .and_then(Value::as_str)
            .with_context(|| format!("batch results line {} has no custom_id", i + 1))?
            .to_string();
        let result = row
            .get("result")
            .with_context(|| format!("batch {id} has no result"))?;
        let kind = result.get("type").and_then(Value::as_str).unwrap_or("");
        if kind != "succeeded" {
            let err = result
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or(kind);
            bail!("batch {id} {err}");
        }
        let message = result
            .get("message")
            .with_context(|| format!("batch {id} has no message"))?;
        out.push((id, parse_learnings(&anthropic_text(message)?)?));
    }
    Ok(out)
}

/// A key goes only to https or to loopback, so a plain HTTP LAN host never sees one
fn key_allowed(base_url: &str) -> bool {
    let base = base_url.trim();
    if let Some(rest) = base.strip_prefix("https://") {
        return !rest.is_empty();
    }
    let Some(rest) = base.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host = match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => authority,
    };
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

fn v1(base: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.ends_with("/v1") {
        base.to_string()
    } else {
        format!("{base}/v1")
    }
}

fn read_json(response: &mut Response<ureq::Body>, url: &str) -> Result<Value> {
    let text = read_body(response, url)?;
    serde_json::from_str(&text).with_context(|| format!("parse {url}"))
}

fn read_body(response: &mut Response<ureq::Body>, url: &str) -> Result<String> {
    let status = response.status().as_u16();
    let text = response
        .body_mut()
        .read_to_string()
        .with_context(|| format!("read {url}"))?;
    if !(200..300).contains(&status) {
        let snippet: String = text.chars().take(300).collect();
        bail!("{url} returned {status}: {snippet}");
    }
    Ok(text)
}

pub fn map_file(client: &Client, path: &Path) -> Result<Learnings> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    client.map_text(&marks::without_summaries(&text))
}

pub fn map_raw(
    client: &Client,
    config: &Config,
    limit: Option<usize>,
) -> Result<Vec<(PathBuf, Learnings)>> {
    let mut files = undistilled_raw(config)?;
    if let Some(limit) = limit {
        files.truncate(limit);
    }
    files
        .into_iter()
        .map(|path| {
            let learnings = map_file(client, &path)?;
            Ok((path, learnings))
        })
        .collect()
}

/// Every archived session the batch may map. The folder under raw/ is the agent, and a configured
/// agent's sessions are never distilled
fn undistilled_raw(config: &Config) -> Result<Vec<PathBuf>> {
    let mut files = raw_markdown(&config.raw_dir())?;
    files.retain(|path| {
        path.strip_prefix(config.raw_dir())
            .ok()
            .and_then(|rel| rel.iter().next())
            .and_then(|agent| agent.to_str())
            .is_none_or(|agent| config.session_agent(agent).is_none())
    });
    Ok(files)
}

fn raw_markdown(root: &Path) -> Result<Vec<PathBuf>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    visit_md(root, &mut out)?;
    out.sort();
    Ok(out)
}

fn visit_md(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries = fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))?;
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => visit_md(&path, out)?,
            Ok(kind)
                if kind.is_file()
                    && path.extension().and_then(|ext| ext.to_str()) == Some("md") =>
            {
                out.push(path);
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{ErrorKind, Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::str;
    use std::sync::atomic::{AtomicU16, AtomicUsize};
    use std::sync::mpsc::{self, TryRecvError};

    use super::*;
    use crate::store::db::Writer;
    use crate::vault::session::{self, Options as CollectOpts, collect_with};
    use crate::{config, text::redact};

    const LEARNINGS: &str = include_str!("../../tests/fixtures/distill/learnings.json");
    const OPENAI: &str = include_str!("../../tests/fixtures/distill/openai-chat.json");
    const ANTHROPIC: &str = include_str!("../../tests/fixtures/distill/anthropic-message.json");
    const CLAUDE_JSONL: &str = include_str!("../../tests/fixtures/sessions/claude.jsonl");

    fn expected_learnings() -> Learnings {
        serde_json::from_str(LEARNINGS).unwrap()
    }

    struct Mock {
        addr: SocketAddr,
        state: Arc<MockState>,
        stop: Option<mpsc::Sender<()>>,
        thread: Option<thread::JoinHandle<()>>,
    }

    struct MockState {
        inflight: AtomicUsize,
        overlap: AtomicBool,
        delay: Mutex<Duration>,
        ps_status: AtomicU16,
        requests: Mutex<Vec<Captured>>,
        openai: String,
        anthropic: String,
        batch_id: Mutex<String>,
        batch_results: Mutex<String>,
    }

    #[derive(Clone)]
    struct Captured {
        method: String,
        path: String,
        body: String,
    }

    impl Mock {
        fn new() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let state = Arc::new(MockState {
                inflight: AtomicUsize::new(0),
                overlap: AtomicBool::new(false),
                delay: Mutex::new(Duration::ZERO),
                ps_status: AtomicU16::new(404),
                requests: Mutex::new(Vec::new()),
                openai: OPENAI.to_string(),
                anthropic: ANTHROPIC.to_string(),
                batch_id: Mutex::new(String::new()),
                batch_results: Mutex::new(String::new()),
            });
            let (stop_tx, stop_rx) = mpsc::channel();
            let thread_state = Arc::clone(&state);
            let thread = thread::spawn(move || serve(&listener, &thread_state, &stop_rx));
            Self {
                addr,
                state,
                stop: Some(stop_tx),
                thread: Some(thread),
            }
        }

        fn base(&self) -> String {
            format!("http://{}", self.addr)
        }

        fn delay(&self, delay: Duration) {
            *self.state.delay.lock().unwrap() = delay;
        }

        fn ps_status(&self, status: u16) {
            self.state.ps_status.store(status, Ordering::SeqCst);
        }

        fn overlapped(&self) -> bool {
            self.state.overlap.load(Ordering::SeqCst)
        }

        fn requests(&self) -> Vec<Captured> {
            self.state.requests.lock().unwrap().clone()
        }
    }

    impl Drop for Mock {
        fn drop(&mut self) {
            drop(self.stop.take());
            let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
            if let Some(thread) = self.thread.take() {
                let (tx, rx) = mpsc::channel();
                thread::spawn(move || {
                    let _ = tx.send(thread.join());
                });
                let _ = rx.recv_timeout(Duration::from_secs(2));
            }
        }
    }

    fn serve(listener: &TcpListener, state: &Arc<MockState>, stop: &mpsc::Receiver<()>) {
        loop {
            match stop.try_recv() {
                Ok(()) | Err(TryRecvError::Disconnected) => break,
                Err(TryRecvError::Empty) => {}
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    let state = Arc::clone(state);
                    thread::spawn(move || {
                        let _ = handle(stream, &state);
                    });
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    }

    fn handle(mut stream: TcpStream, state: &MockState) -> Result<()> {
        // macOS hands an accepted socket the listener's non-blocking flag, so a read of a body
        // that has not landed yet fails with EWOULDBLOCK instead of waiting
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        let (method, path, body) = read_request(&mut stream)?;
        state.requests.lock().unwrap().push(Captured {
            method: method.clone(),
            path: path.clone(),
            body: body.clone(),
        });

        let n = state.inflight.fetch_add(1, Ordering::SeqCst) + 1;
        if n > 1 {
            state.overlap.store(true, Ordering::SeqCst);
        }
        let delay = *state.delay.lock().unwrap();
        if !delay.is_zero() {
            thread::sleep(delay);
        }

        let (status, content_type, payload) = route(state, &method, &path, &body);
        state.inflight.fetch_sub(1, Ordering::SeqCst);
        write_response(&mut stream, status, content_type, &payload)
    }

    fn route(
        state: &MockState,
        method: &str,
        path: &str,
        body: &str,
    ) -> (u16, &'static str, String) {
        let path = path.split('?').next().unwrap_or(path);
        if method == "POST" && path.ends_with("/chat/completions") {
            return (200, "application/json", state.openai.clone());
        }
        if method == "GET" && path.ends_with("/api/ps") {
            let status = state.ps_status.load(Ordering::SeqCst);
            return (
                status,
                "application/json",
                json!({"models": []}).to_string(),
            );
        }
        if method == "POST" && path.ends_with("/messages/batches") {
            let id = "msgbatch_fixture";
            *state.batch_id.lock().unwrap() = id.to_string();
            *state.batch_results.lock().unwrap() = batch_results(body, &state.anthropic);
            let created = json!({
                "id": id,
                "type": "message_batch",
                "processing_status": "ended",
            });
            return (200, "application/json", created.to_string());
        }
        if method == "POST" && path.ends_with("/messages") {
            return (200, "application/json", state.anthropic.clone());
        }
        if method == "GET" && path.contains("/messages/batches/") && path.ends_with("/results") {
            return (
                200,
                "application/x-jsonl",
                state.batch_results.lock().unwrap().clone(),
            );
        }
        if method == "GET" && path.contains("/messages/batches/") {
            let id = state.batch_id.lock().unwrap().clone();
            let status = json!({
                "id": id,
                "type": "message_batch",
                "processing_status": "ended",
            });
            return (200, "application/json", status.to_string());
        }
        (
            404,
            "application/json",
            json!({"error": "not found"}).to_string(),
        )
    }

    fn batch_results(request: &str, message: &str) -> String {
        let Ok(value) = serde_json::from_str::<Value>(request) else {
            return String::new();
        };
        let Some(requests) = value.get("requests").and_then(Value::as_array) else {
            return String::new();
        };
        let message: Value = serde_json::from_str(message).unwrap_or(Value::Null);
        requests
            .iter()
            .filter_map(|row| row.get("custom_id").and_then(Value::as_str))
            .map(|id| {
                json!({
                    "custom_id": id,
                    "result": {"type": "succeeded", "message": message},
                })
                .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn read_request(stream: &mut TcpStream) -> Result<(String, String, String)> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 2048];
        loop {
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(at) = find_headers_end(&buf) {
                let headers = str::from_utf8(&buf[..at]).context("request headers")?;
                let mut lines = headers.split("\r\n");
                let start = lines.next().unwrap_or("");
                let mut parts = start.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("/").to_string();
                let mut content_length = 0usize;
                for line in lines {
                    let Some((name, value)) = line.split_once(':') else {
                        continue;
                    };
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = buf[at..].to_vec();
                while body.len() < content_length {
                    let n = stream.read(&mut tmp)?;
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&tmp[..n]);
                }
                body.truncate(content_length);
                let body = String::from_utf8_lossy(&body).into_owned();
                return Ok((method, path, body));
            }
            if buf.len() > 1_000_000 {
                bail!("request too large");
            }
        }
        bail!("empty request")
    }

    fn find_headers_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
    }

    fn write_response(
        stream: &mut TcpStream,
        status: u16,
        content_type: &str,
        body: &str,
    ) -> Result<()> {
        let reason = if status == 200 { "OK" } else { "Error" };
        let header = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(header.as_bytes())?;
        stream.write_all(body.as_bytes())?;
        stream.flush()?;
        Ok(())
    }

    fn openai_client(mock: &Mock) -> Client {
        Client::new(Options {
            provider: DistillProvider::Openai,
            base_url: mock.base(),
            timeout: Duration::from_secs(5),
            ..Options::default()
        })
    }

    fn anthropic_client(mock: &Mock, provider: DistillProvider) -> Client {
        Client::new(Options {
            provider,
            model: "claude-haiku-5-5".to_string(),
            base_url: mock.base(),
            api_key: Some("test-key".to_string()),
            timeout: Duration::from_secs(5),
            poll_every: Duration::ZERO,
            poll_deadline: Duration::from_secs(2),
            ..Options::default()
        })
    }

    fn collected_claude() -> (tempfile::TempDir, PathBuf, String) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let vault = dir.path().join("vault");
        let data = dir.path().join("data");
        let claude = home.join(".claude/projects/-home-alice-Projects-webapp");
        fs::create_dir_all(home.join("Projects/webapp")).unwrap();
        fs::create_dir_all(&claude).unwrap();
        fs::create_dir_all(&vault).unwrap();
        fs::create_dir_all(&data).unwrap();
        let secret = redact::github_token();
        let jsonl = session::with_home(CLAUDE_JSONL, &home).replace("{{SECRET}}", &secret);
        fs::write(claude.join("a1b2c3d4-0000-4000.jsonl"), jsonl).unwrap();
        let config = config::parse(&format!(
            r#"
vault = "{vault}"
data_dir = "{data}"
[[sources]]
name = "vault"
path = "{vault}"
glob = "**/*.md"
scope = "global"
read_only = false
"#,
            vault = vault.display(),
            data = data.display(),
        ))
        .unwrap();
        let opts = CollectOpts {
            home,
            claude: Some(dir.path().join("home/.claude/projects")),
            codex: None,
            opencode: None,
            grok: None,
            limit: None,
        };
        let writer = Writer::open(&config).unwrap();
        collect_with(&config, &opts, &writer).unwrap();
        let path = config
            .raw_dir()
            .join("claude/2026-10/a1b2c3d4-0000-4000.md");
        let text = fs::read_to_string(&path).unwrap();
        (dir, path, text)
    }

    fn prompt_tokens(body: &str, provider: DistillProvider) -> usize {
        let value: Value = serde_json::from_str(body).unwrap();
        match provider {
            DistillProvider::Openai => {
                let messages = value.get("messages").and_then(Value::as_array).unwrap();
                messages
                    .iter()
                    .filter_map(|msg| msg.get("content").and_then(Value::as_str))
                    .map(count_tokens)
                    .sum()
            }
            DistillProvider::Anthropic | DistillProvider::AnthropicBatch => {
                let system = value.get("system").and_then(Value::as_str).unwrap_or("");
                let user = value
                    .pointer("/messages/0/content")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        value
                            .pointer("/params/messages/0/content")
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("");
                let system = if system.is_empty() {
                    value
                        .pointer("/params/system")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                } else {
                    system
                };
                count_tokens(system) + count_tokens(user)
            }
        }
    }

    #[test]
    fn parse_learnings_accepts_fenced_json() {
        let fenced = format!("```json\n{LEARNINGS}\n```\n");
        let wrapped = format!("here you go\n{LEARNINGS}\nthanks");
        assert_eq!(parse_learnings(&fenced).unwrap(), expected_learnings());
        assert_eq!(parse_learnings(&wrapped).unwrap(), expected_learnings());
        assert!(parse_learnings("not json").is_err());
    }

    #[test]
    fn prompts_fit_the_m1_budget() {
        let session = "word ".repeat(20_000);
        let (system, user) = fit_prompt(&session, PROMPT_TOKENS);
        let total = count_tokens(&system) + count_tokens(&user);
        assert!(total <= PROMPT_TOKENS, "{total}");
        assert!(total >= PROMPT_TOKENS * 9 / 10, "{total}");
        assert!(user.contains("dropped"), "{user}");
    }

    #[test]
    fn recorded_fixture_session_gives_valid_json() {
        let mock = Mock::new();
        let client = openai_client(&mock);
        let (_dir, path, text) = collected_claude();
        assert!(text.contains("report page"), "{text}");

        let learnings = map_file(&client, &path).unwrap();
        assert_eq!(learnings, expected_learnings());

        let captured = mock.requests();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].method, "POST");
        assert!(captured[0].path.ends_with("/chat/completions"));
        assert!(
            captured[0].body.contains("report page"),
            "{}",
            captured[0].body
        );
        assert_eq!(learnings.decisions.len(), 1);
        assert_eq!(learnings.corrections.len(), 1);
        assert_eq!(learnings.gotchas.len(), 1);
        assert_eq!(learnings.commands.len(), 1);
    }

    #[test]
    fn openai_compatible_maps_a_session() {
        let mock = Mock::new();
        let client = openai_client(&mock);
        let learnings = client.map_text("why is the report page slow").unwrap();
        assert_eq!(learnings, expected_learnings());
        assert_eq!(mock.requests().len(), 1);
        assert!(mock.requests()[0].path.ends_with("/chat/completions"));
    }

    #[test]
    fn an_openai_endpoint_that_is_not_ollama_is_ready() {
        let mock = Mock::new();
        assert!(openai_client(&mock).ready().unwrap());
    }

    #[test]
    fn an_endpoint_behind_an_auth_proxy_is_not_ready() {
        for status in [401, 403] {
            let mock = Mock::new();
            mock.ps_status(status);
            assert!(!openai_client(&mock).ready().unwrap(), "{status}");
        }
    }

    #[test]
    fn a_hosted_https_gateway_that_refuses_the_probe_is_ready() {
        let mock = Mock::new();
        mock.ps_status(403);
        let client = Client::new(Options {
            provider: DistillProvider::Openai,
            base_url: mock.base().replacen("http://", "https://", 1),
            timeout: Duration::from_secs(5),
            ..Options::default()
        });
        assert!(client.ready().unwrap());
        assert!(mock.requests().is_empty());
    }

    #[test]
    fn a_hosted_https_gateway_never_takes_the_ollama_lock() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("ollama.lock");
        let client = Client::new(Options {
            provider: DistillProvider::Openai,
            base_url: "https://gateway.example/v1".into(),
            timeout: Duration::from_secs(5),
            lock: Some(lock.clone()),
            ..Options::default()
        });
        assert!(client.ready().unwrap());
        assert!(client.hold_host().unwrap().is_none());
        assert!(!lock.exists());

        // Another process on the Ollama host holds the lock, and the gateway does not wait for it
        let other = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock)
            .unwrap();
        other.lock().unwrap();
        assert!(client.ready().unwrap());
        assert!(client.hold_host().unwrap().is_none());
    }

    #[test]
    fn a_second_brain_process_never_calls_ollama_at_once() {
        let mock = Mock::new();
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("ollama.lock");
        let client = Client::new(Options {
            provider: DistillProvider::Openai,
            base_url: mock.base(),
            timeout: Duration::from_secs(5),
            lock: Some(lock.clone()),
            ..Options::default()
        });
        let other = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock)
            .unwrap();
        other.lock().unwrap();
        assert!(!client.ready().unwrap());
        assert!(mock.requests().is_empty());

        drop(other);
        assert!(client.ready().unwrap());
        client.map_text("why is the report page slow").unwrap();
    }

    #[test]
    fn anthropic_messages_maps_a_session() {
        let mock = Mock::new();
        let client = anthropic_client(&mock, DistillProvider::Anthropic);
        let learnings = client.map_text("why is the report page slow").unwrap();
        assert_eq!(learnings, expected_learnings());
        let captured = mock.requests();
        assert_eq!(captured.len(), 1);
        assert!(captured[0].path.ends_with("/messages"));
        assert!(
            !captured[0].path.contains("batches"),
            "{}",
            captured[0].path
        );
    }

    #[test]
    fn anthropic_batch_maps_sessions() {
        let mock = Mock::new();
        let client = anthropic_client(&mock, DistillProvider::AnthropicBatch);
        let rows = client
            .map_many(&[
                ("s1".to_string(), "first session".to_string()),
                ("s2".to_string(), "second session".to_string()),
            ])
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "s1");
        assert_eq!(rows[1].0, "s2");
        assert_eq!(rows[0].1, expected_learnings());
        let paths: Vec<_> = mock.requests().into_iter().map(|r| r.path).collect();
        assert!(
            paths.iter().any(|p| p.ends_with("/messages/batches")),
            "{paths:?}"
        );
        assert!(paths.iter().any(|p| p.ends_with("/results")), "{paths:?}");
    }

    #[test]
    fn m1_client_sends_one_request_at_a_time() {
        let mock = Mock::new();
        mock.delay(Duration::from_millis(80));
        let client = openai_client(&mock);
        let a = client.clone();
        let b = client;
        let (tx, rx) = mpsc::channel();
        let tx2 = tx.clone();
        thread::spawn(move || {
            let _ = tx.send(a.map_text("one"));
        });
        thread::spawn(move || {
            let _ = tx2.send(b.map_text("two"));
        });
        for _ in 0..2 {
            rx.recv_timeout(Duration::from_secs(5))
                .expect("map timed out")
                .unwrap();
        }
        assert!(!mock.overlapped());
        assert_eq!(mock.requests().len(), 2);
    }

    #[test]
    fn m1_prompts_are_about_4k_tokens() {
        let mock = Mock::new();
        let client = openai_client(&mock);
        let session = "word ".repeat(20_000);
        client.map_text(&session).unwrap();
        let body = &mock.requests()[0].body;
        let total = prompt_tokens(body, DistillProvider::Openai);
        assert!(total <= PROMPT_TOKENS, "{total}");
        assert!(total >= PROMPT_TOKENS * 9 / 10, "{total}");
    }

    #[test]
    fn a_key_goes_only_to_https_or_loopback() {
        assert!(key_allowed("https://api.anthropic.com"));
        assert!(key_allowed("http://127.0.0.1:11434"));
        assert!(key_allowed("http://localhost:11434/v1"));
        assert!(key_allowed("http://[::1]:11434"));
        assert!(!key_allowed("http://ollama.lan:11434"));
        assert!(!key_allowed("http://api.anthropic.com"));
        assert!(!key_allowed("ollama.lan:11434"));
    }

    #[test]
    fn anthropic_refuses_a_plain_http_base_url() {
        let client = Client::new(Options {
            provider: DistillProvider::Anthropic,
            base_url: "http://ollama.lan:8080".to_string(),
            api_key: Some("test-key".to_string()),
            timeout: Duration::from_secs(5),
            ..Options::default()
        });
        let err = client.map_text("session").unwrap_err().to_string();
        assert!(err.contains("plain HTTP"), "{err}");
    }

    #[test]
    fn m1_client_stops_when_detections_are_busy() {
        let mock = Mock::new();
        let client = openai_client(&mock);
        client.set_busy();
        let err = client.map_text("session").unwrap_err().to_string();
        assert!(err.contains("busy"), "{err}");
        assert!(mock.requests().is_empty());
    }

    #[test]
    fn the_batch_walk_leaves_a_configured_agents_sessions_out() {
        let dir = tempfile::tempdir().unwrap();
        let (vault, data) = (dir.path().join("vault"), dir.path().join("data"));
        let config = config::parse(&format!(
            "vault = \"{vault}\"\ndata_dir = \"{data}\"\n[[sources]]\nname = \"vault\"\npath = \"{vault}\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n[[session_agents]]\nname = \"screen\"\nscope = \"personal\"\n",
            vault = vault.display(),
            data = data.display()
        ))
        .unwrap();
        for file in ["claude/2026-12/a.md", "screen/2026-12/hour.md"] {
            let path = config.raw_dir().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "# s\n\n## user\n\nhello\n").unwrap();
        }
        let files = undistilled_raw(&config).unwrap();
        assert_eq!(files, [config.raw_dir().join("claude/2026-12/a.md")]);
    }
}
