pub mod edit;
pub mod obsidian;

use std::collections::BTreeMap;
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::net::IpAddr;
use std::path::{self, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::text::marks::{CLAUDE, CODEX, GROK, OPENCODE};
use crate::text::props::PropType;

pub const SESSIONS: &str = "sessions";

/// Names a configured session agent cannot take: the four agents brain collects, the names brain
/// signs its own notes with, the eval writers, and the two folders the client's spool keeps beside its agents
const RESERVED_AGENTS: [&str; 10] = [
    CLAUDE,
    CODEX,
    OPENCODE,
    GROK,
    "brain",
    "compaction",
    "locomo",
    "longmemeval",
    "writes",
    "rejected",
];

/// A note's name ends in exactly `.md`, and `NOTE.MD` is not a note
#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "the extension is exactly `.md`, a case-insensitive match would accept `NOTE.MD`"
)]
pub fn is_note_name(name: &str) -> bool {
    name.ends_with(".md")
}

pub fn is_session_archive(path: &str) -> bool {
    path.starts_with("sessions/")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Global,
    Project,
    Personal,
    Finance,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeRule {
    pub glob: String,
    pub scope: Scope,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub name: String,
    pub path: PathBuf,
    pub glob: String,
    pub scope: Scope,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub scope_rules: Vec<ScopeRule>,
    #[serde(default)]
    pub url_template: Option<String>,
    pub read_only: bool,
    /// The owner may edit, create, rename and delete its notes from the web UI
    #[serde(default)]
    pub ui_writable: bool,
    /// Scopes the server sets and no file can change: a match here wins over the file's own
    /// frontmatter. Filled from `[[session_agents]]` for the sessions source, never read from the file
    #[serde(skip)]
    pub forced_scopes: Vec<ScopeRule>,
}

/// A session agent beyond the four brain collects itself: a program that pushes its own sessions
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionAgent {
    /// The agent name a push carries, and its folder under `raw/`
    pub name: String,
    /// The scope of every session it pushes. The server sets it, whatever the pushed text says
    pub scope: Scope,
    /// Whether its sessions take part in a search that does not name the agent. Off, since such a
    /// program pushes a stream, and a stream would bury the notes a search is for
    #[serde(default)]
    pub search: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DistillProvider {
    #[default]
    Openai,
    Anthropic,
    AnthropicBatch,
}

impl DistillProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Anthropic => "anthropic",
            Self::AnthropicBatch => "anthropic-batch",
        }
    }
}

fn default_distill_model() -> String {
    "qwen3-vl:4b-instruct".to_string()
}

fn default_distill_base() -> String {
    "http://localhost:11434".to_string()
}

fn default_prompt_tokens() -> usize {
    4000
}

fn default_idle_secs() -> u64 {
    600
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Distill {
    #[serde(default)]
    pub provider: DistillProvider,
    #[serde(default = "default_distill_model")]
    pub model: String,
    #[serde(default = "default_distill_base")]
    pub base_url: String,
    #[serde(default = "default_prompt_tokens")]
    pub prompt_tokens: usize,
    /// A pushed session waits this long with no new push before the server distills it
    #[serde(default = "default_idle_secs")]
    pub idle_secs: u64,
}

impl Default for Distill {
    fn default() -> Self {
        Self {
            provider: DistillProvider::default(),
            model: default_distill_model(),
            base_url: default_distill_base(),
            prompt_tokens: default_prompt_tokens(),
            idle_secs: default_idle_secs(),
        }
    }
}

pub const DEFAULT_OLLAMA_URL: &str = "http://localhost:11434";
pub const DEFAULT_CAPTION_MODEL: &str = "qwen3-vl:4b-instruct";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Extract {
    #[serde(default)]
    pub ollama_url: Option<String>,
    #[serde(default)]
    pub caption_model: Option<String>,
    #[serde(default)]
    pub pdf_extractor: Option<String>,
    /// The host lock every Ollama call takes, set from `data_dir` at parse
    #[serde(skip)]
    pub lock: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub vault: PathBuf,
    pub data_dir: PathBuf,
    #[serde(default)]
    pub repos: Option<PathBuf>,
    #[serde(default)]
    pub audio: Audio,
    pub sources: Vec<Source>,
    #[serde(default)]
    pub distill: Distill,
    #[serde(default)]
    pub extract: Extract,
    #[serde(default)]
    pub upload: Upload,
    #[serde(default)]
    pub daily: Daily,
    #[serde(default)]
    pub nightly: Nightly,
    #[serde(default)]
    pub decay: Decay,
    #[serde(default)]
    pub gpu: Gpu,
    #[serde(default)]
    pub search: Search,
    #[serde(default)]
    pub ui: Ui,
    #[serde(default)]
    pub server: Server,
    #[serde(default)]
    pub mcp: Mcp,
    #[serde(default)]
    pub context: SessionStart,
    /// Programs that may push sessions of their own, each under its name
    #[serde(default)]
    pub session_agents: Vec<SessionAgent>,
    /// Property types that win over the ones inferred from the notes
    #[serde(default)]
    pub properties: BTreeMap<String, PropType>,
}

/// The context a session starts with
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SessionStart {
    /// The tokens the profile and the memory index share, newest whole and older as one line each.
    /// Unset prints both as before
    #[serde(default)]
    pub budget_tokens: Option<usize>,
}

/// Which optional MCP tool groups the server lists, see `mcp::GROUPS`. The core tools are always on
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mcp {
    /// Every group when the key is absent, none when it is an empty list
    #[serde(default = "all_tool_groups")]
    pub tools: Vec<ToolGroup>,
}

impl Default for Mcp {
    fn default() -> Self {
        Self {
            tools: all_tool_groups(),
        }
    }
}

/// An optional group of MCP tools, named in `[mcp] tools`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolGroup {
    Tasks,
    Query,
    Owner,
    Code,
    Reviews,
}

impl ToolGroup {
    pub const ALL: [Self; 5] = [
        Self::Tasks,
        Self::Query,
        Self::Owner,
        Self::Code,
        Self::Reviews,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tasks => "tasks",
            Self::Query => "query",
            Self::Owner => "owner",
            Self::Code => "code",
            Self::Reviews => "reviews",
        }
    }
}

fn all_tool_groups() -> Vec<ToolGroup> {
    ToolGroup::ALL.to_vec()
}

/// The web UI login
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Ui {
    /// The proxies whose `Remote-User`, `X-Forwarded-Host` and `X-Forwarded-Proto` the UI takes
    #[serde(default)]
    pub remote_user_proxies: Vec<Net>,
}

/// Who calls `/api` and `/mcp` with no token
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Server {
    /// The networks whose callers need no token while the server runs with no acl file
    #[serde(default)]
    pub trusted_networks: Vec<Net>,
    /// The host names this server answers to, which a trusted caller's request must name. A page
    /// in a browser that reached brain under another name is not such a caller
    #[serde(default)]
    pub hosts: Vec<String>,
}

/// An address or a CIDR range, such as `10.0.0.5`, `172.18.0.0/16` or `fd00::/8`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Net {
    addr: IpAddr,
    prefix: u8,
}

impl Display for Net {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

/// The ranges no host on the internet has: private, CGNAT, unique local, link-local and loopback
const PRIVATE: [&str; 8] = [
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "100.64.0.0/10",
    "127.0.0.0/8",
    "fc00::/7",
    "fe80::/10",
    "::1/128",
];

impl TryFrom<String> for Net {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let bad = || format!("{text:?} is not an address or a CIDR range");
        let (addr, prefix) = match text.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix)),
            None => (text.as_str(), None),
        };
        let addr = addr
            .trim()
            .parse::<IpAddr>()
            .map_err(|_| bad())?
            .to_canonical();
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(prefix) => prefix.trim().parse::<u8>().map_err(|_| bad())?,
            None => max,
        };
        if prefix > max {
            return Err(bad());
        }

        Ok(Self { addr, prefix })
    }
}

impl Net {
    /// True when the whole range lies inside one of `PRIVATE`
    pub fn is_private(&self) -> bool {
        PRIVATE
            .iter()
            .filter_map(|range| Self::try_from((*range).to_string()).ok())
            .any(|range| range.prefix <= self.prefix && range.contains(self.addr))
    }

    /// True for `0.0.0.0/0` and `::/0`, which hold every address of their family
    pub fn is_everyone(&self) -> bool {
        self.prefix == 0
    }

    /// True when the two ranges share an address
    pub fn overlaps(&self, other: &Self) -> bool {
        self.contains(other.addr) || other.contains(self.addr)
    }

    pub fn holds_loopback(&self) -> bool {
        ["127.0.0.0/8", "::1/128"]
            .iter()
            .filter_map(|range| Self::try_from((*range).to_string()).ok())
            .any(|range| self.overlaps(&range))
    }

    /// An IPv4 peer on a dual-stack socket shows as `::ffff:a.b.c.d` and matches an IPv4 range
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip.to_canonical()) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                u32::from(net) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                u128::from(net) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

/// The slow-search warning and the search log file
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Search {
    /// A search that takes longer than this many milliseconds is logged as slow
    #[serde(default = "default_slow_ms")]
    pub slow_ms: u64,
    /// The search log file, relative to the data folder. Unset or empty writes no file
    #[serde(default)]
    pub log: Option<PathBuf>,
    /// The log is renamed to `<log>.1` once it passes this size
    #[serde(default = "default_log_max_mb")]
    pub log_max_mb: u64,
    /// Load the embedder when the server starts, so the first searches have a query vector
    #[serde(default)]
    pub warm_embedder: bool,
    /// The reranker search loads: a hub repo `owner/name` or a model folder, with an optional `:file`
    #[serde(default)]
    pub reranker: Option<RerankModel>,
}

fn default_slow_ms() -> u64 {
    1000
}

fn default_log_max_mb() -> u64 {
    50
}

impl Default for Search {
    fn default() -> Self {
        Self {
            slow_ms: default_slow_ms(),
            log: None,
            log_max_mb: default_log_max_mb(),
            warm_embedder: false,
            reranker: None,
        }
    }
}

impl Search {
    /// The model `reranker` names, or the default one when the key is absent
    pub fn reranker(&self) -> RerankModel {
        self.reranker.clone().unwrap_or_else(RerankModel::built_in)
    }
}

pub(crate) const JINA_REPO: &str = "jinaai/jina-reranker-v2-base-multilingual";

/// A reranker `[search] reranker` names for search, or `brain models bench --rerank` times
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub enum RerankModel {
    /// A hub repo with the layout of the onnx-community exports, as `owner/name`
    Hub { repo: String, file: Option<String> },
    /// A folder with the same layout on disk
    Dir { dir: PathBuf, file: Option<String> },
}

impl TryFrom<String> for RerankModel {
    type Error = String;

    fn try_from(spec: String) -> Result<Self, Self::Error> {
        Self::parse(&spec).map_err(|err| format!("{err:#}"))
    }
}

impl RerankModel {
    /// The reranker search loads when `[search] reranker` is not set
    pub fn built_in() -> Self {
        Self::Hub {
            repo: JINA_REPO.to_string(),
            file: None,
        }
    }

    /**
     * `owner/name` on the hub, or a folder on disk. Either loads `onnx/model_fp16.onnx` on CUDA and
     * `onnx/model_quantized.onnx` on the CPU, as the default reranker does, and the tokenizer
     * files at the root. A `:file` suffix loads that file on both devices
     **/
    pub fn parse(spec: &str) -> Result<Self> {
        let (base, file) = match spec.split_once(':') {
            Some((_, "")) => bail!("{spec}: no file after the `:`"),
            Some((base, file)) => (base, Some(file.to_string())),
            None => (spec, None),
        };
        let path = Path::new(base);
        if path.is_dir() || path.is_absolute() || base.starts_with('.') {
            let dir = path::absolute(path).with_context(|| format!("resolve {base}"))?;
            return Ok(Self::Dir { dir, file });
        }

        match base.split('/').collect::<Vec<_>>()[..] {
            [owner, name] if !owner.is_empty() && !name.is_empty() => Ok(Self::Hub {
                repo: base.to_string(),
                file,
            }),
            _ => bail!(
                "{spec}: give a hub repo as owner/name or a model folder, either with an optional :file"
            ),
        }
    }

    /// The spec `parse` reads back, a folder made absolute, as the parent hands it to the child
    pub fn spec(&self) -> String {
        let (base, file) = match self {
            Self::Hub { repo, file } => (repo.clone(), file),
            Self::Dir { dir, file } => (dir.display().to_string(), file),
        };
        file.as_ref()
            .map_or_else(|| base.clone(), |file| format!("{base}:{file}"))
    }
}

/// Where the daily notes live and how their files are named, see `daily.rs`
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Daily {
    /// `<source>/<folder>`, the notes directly inside it are the daily notes
    #[serde(default = "default_daily_folder")]
    pub folder: String,
    /// More `<source>/<folder>` entries the calendar shows, capture never writes to them
    #[serde(default)]
    pub extra_folders: Vec<String>,
    /// A file name with `YYYY`, `MM` and `DD`. `*` matches any text and is `daily` in a new note
    #[serde(default = "default_daily_format")]
    pub format: String,
    /// `<source>/<path>` of the note a new daily note starts from
    #[serde(default)]
    pub template: Option<String>,
}

impl Default for Daily {
    fn default() -> Self {
        Self {
            folder: default_daily_folder(),
            extra_folders: Vec::new(),
            format: default_daily_format(),
            template: None,
        }
    }
}

fn default_daily_folder() -> String {
    "notes/journal".to_string()
}

fn default_daily_format() -> String {
    "YYYY-MM-DD-*.md".to_string()
}

/// How `brain decay` judges notes
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Decay {
    /// Folder names whose notes never go stale by age, such as `journal`, at any depth
    #[serde(default)]
    pub exempt_folders: Vec<String>,
}

/// What the server runs once a day, see `nightly.rs`
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Nightly {
    /// The UTC hour after which the day's run starts
    #[serde(default = "default_nightly_hour")]
    pub hour: u32,
    #[serde(default = "default_nightly_decay")]
    pub decay: NightlyMode,
    #[serde(default = "default_nightly_consolidate")]
    pub consolidate: NightlyMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NightlyMode {
    Off,
    DryRun,
    Apply,
}

fn default_nightly_hour() -> u32 {
    3
}

// Decay starts as a dry run, so the owner tunes the half-lives against its reports first
fn default_nightly_decay() -> NightlyMode {
    NightlyMode::DryRun
}

fn default_nightly_consolidate() -> NightlyMode {
    NightlyMode::Apply
}

impl Default for Nightly {
    fn default() -> Self {
        Self {
            hour: default_nightly_hour(),
            decay: default_nightly_decay(),
            consolidate: default_nightly_consolidate(),
        }
    }
}

/// How brain shares the GPU with other jobs that train or run models on it
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gpu {
    /// The file the ML jobs hold with `flock` while they run. brain stays on the CPU while it is held
    #[serde(default)]
    pub yield_lock: Option<PathBuf>,
    /// The most GPU memory the embedder and the reranker arenas hold together
    #[serde(default = "default_vram_mb")]
    pub vram_mb: u64,
    /// Windows per embedder batch on CUDA, and chunks per writer group. The CPU always uses 8
    #[serde(default = "default_embed_batch")]
    pub embed_batch: usize,
}

/// Stays at the CPU size until `brain models bench` has measured a larger one on a GPU
fn default_embed_batch() -> usize {
    8
}

/// The embedder's share of the default `vram_mb`, sized for the int8 file
const EMBED_ARENA_MB: u64 = 1408;
/// fp32 weights of about 1060 MB plus room for a 20-doc rerank
const RERANK_ARENA_MB: u64 = 1664;

fn default_vram_mb() -> u64 {
    EMBED_ARENA_MB + RERANK_ARENA_MB
}

impl Default for Gpu {
    fn default() -> Self {
        Self {
            yield_lock: None,
            vram_mb: default_vram_mb(),
            embed_batch: default_embed_batch(),
        }
    }
}

impl Gpu {
    /// `embed_batch`, capped so a batch of the longest windows fits what the embedder arena has
    /// left after the weights. At least 1
    pub fn embed_group(&self) -> usize {
        let fits = batch_cap(self.embed_bytes()).unwrap_or(1);
        self.embed_batch.min(fits).max(1)
    }

    /// The embedder's part of `vram_mb`, in the ratio of what each model needs
    pub fn embed_bytes(&self) -> usize {
        mb_to_bytes(self.embed_mb())
    }

    /// The reranker's part, the rest of `vram_mb`
    pub fn rerank_bytes(&self) -> usize {
        mb_to_bytes(self.rerank_mb())
    }

    pub(crate) fn rerank_mb(&self) -> u64 {
        self.vram_mb.saturating_sub(self.embed_mb())
    }

    pub(crate) fn embed_mb(&self) -> u64 {
        self.vram_mb.saturating_mul(EMBED_ARENA_MB) / default_vram_mb()
    }
}

fn mb_to_bytes(mb: u64) -> usize {
    usize::try_from(mb.saturating_mul(1024 * 1024)).unwrap_or(usize::MAX)
}

/// What the int8 weights and the fixed buffers hold of the arena, in MB. There is no fp32 token
/// table
const FIXED_MB: u64 = 300;
/// An estimate of the activations of one window of the longest size (350 tokens and the prompt)
const WINDOW_MB: u64 = 8;

/// Windows per batch that fit an arena of `arena_bytes` after the weights, `None` when not even
/// one fits. A zero arena has no limit
pub fn batch_cap(arena_bytes: usize) -> Option<usize> {
    if arena_bytes == 0 {
        return Some(usize::MAX);
    }
    let arena_mb = u64::try_from(arena_bytes / (1024 * 1024)).unwrap_or(u64::MAX);
    let fits = usize::try_from(arena_mb.saturating_sub(FIXED_MB) / WINDOW_MB).unwrap_or(usize::MAX);
    (fits > 0).then_some(fits)
}

/// Limits for `POST /api/inbox`
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upload {
    #[serde(default = "default_upload_max_bytes")]
    pub max_bytes: u64,
}

fn default_upload_max_bytes() -> u64 {
    100 * 1024 * 1024
}

impl Default for Upload {
    fn default() -> Self {
        Self {
            max_bytes: default_upload_max_bytes(),
        }
    }
}

/// whisper.cpp for the audio dropped in `inbox/`. With no `model` the files stay in the inbox
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Audio {
    #[serde(default = "default_whisper")]
    pub whisper: String,
    #[serde(default)]
    pub model: Option<PathBuf>,
    /// A whisper.cpp language code, or `auto` to let it detect one
    #[serde(default = "default_language")]
    pub language: String,
    #[serde(default = "default_ffmpeg")]
    pub ffmpeg: String,
    /// whisper.cpp picks its own default when this is unset
    #[serde(default)]
    pub threads: Option<u32>,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
}

fn default_whisper() -> String {
    "whisper-cli".into()
}

fn default_language() -> String {
    "auto".into()
}

fn default_ffmpeg() -> String {
    "ffmpeg".into()
}

fn default_timeout() -> u64 {
    1800
}

impl Default for Audio {
    fn default() -> Self {
        Self {
            whisper: default_whisper(),
            model: None,
            language: default_language(),
            ffmpeg: default_ffmpeg(),
            threads: None,
            timeout_seconds: default_timeout(),
        }
    }
}

impl Audio {
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_seconds)
    }
}

/// Stands on a `scope` line of broken frontmatter whose value cannot be read from that line
pub const UNREAD: &str = "unread";

/// One word of a scope that is no exact name
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Word {
    Scope(Scope),
    Unknown,
    Unread,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
            Self::Personal => "personal",
            Self::Finance => "finance",
        }
    }

    pub fn parse_name(name: &str) -> Option<Self> {
        match name {
            "global" => Some(Self::Global),
            "project" => Some(Self::Project),
            "personal" => Some(Self::Personal),
            "finance" => Some(Self::Finance),
            _ => None,
        }
    }

    /// The one fewer clients may read, `finance` being the last
    #[must_use]
    pub fn narrower(self, other: Self) -> Self {
        let rank = |scope| match scope {
            Self::Global => 0,
            Self::Project => 1,
            Self::Personal => 2,
            Self::Finance => 3,
        };
        if rank(other) > rank(self) {
            other
        } else {
            self
        }
    }

    /**
     * Reads a scope that is no exact name: each word in it, in any case. Broken frontmatter gives the
     * line as it stands, so the key itself is no word of it
     **/
    pub fn words(named: &str) -> impl Iterator<Item = Word> {
        named
            .split(|c: char| !c.is_alphanumeric())
            .map(str::to_lowercase)
            .filter(|word| !word.is_empty() && word != "scope")
            .map(|word| match Self::parse_name(&word) {
                Some(scope) => Word::Scope(scope),
                None if word == UNREAD => Word::Unread,
                None => Word::Unknown,
            })
    }
}

impl Extract {
    pub fn ollama_url(&self) -> &str {
        self.ollama_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .unwrap_or(DEFAULT_OLLAMA_URL)
    }

    /// True when `pdf_extractor = "docling"`. Anything else uses `pdftotext`
    pub fn docling(&self) -> bool {
        self.pdf_extractor
            .as_deref()
            .is_some_and(|name| name.trim().eq_ignore_ascii_case("docling"))
    }

    pub fn caption_model(&self) -> &str {
        self.caption_model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .unwrap_or(DEFAULT_CAPTION_MODEL)
    }

    /// Every Ollama call takes the host lock in `data_dir`
    fn lock_under(&mut self, data_dir: &Path) {
        self.lock = Some(data_dir.join("ollama.lock"));
    }
}

impl Config {
    /// The configured agents a search leaves out unless it names them
    pub fn hidden_agents(&self) -> Vec<String> {
        self.session_agents
            .iter()
            .filter(|agent| !agent.search)
            .map(|agent| agent.name.clone())
            .collect()
    }

    /// The configured agent of that name. None for the four built-in agents and for any other name
    pub fn session_agent(&self, name: &str) -> Option<&SessionAgent> {
        self.session_agents.iter().find(|agent| agent.name == name)
    }

    pub fn source(&self, name: &str) -> Option<&Source> {
        self.sources.iter().find(|source| source.name == name)
    }

    pub fn index_db(&self) -> PathBuf {
        self.data_dir.join("index.db")
    }

    pub fn personal_db(&self) -> PathBuf {
        self.data_dir.join("personal.db")
    }

    pub fn raw_dir(&self) -> PathBuf {
        self.data_dir.join("raw")
    }

    pub fn sessions_source(&self) -> Source {
        Source {
            name: SESSIONS.to_string(),
            path: self.raw_dir(),
            glob: "**/*.md".to_string(),
            scope: Scope::Project,
            project: None,
            scope_rules: Vec::new(),
            url_template: None,
            read_only: true,
            ui_writable: false,
            forced_scopes: self.agent_scopes(),
        }
    }

    /// One rule per configured agent, for its folder under `raw/`
    fn agent_scopes(&self) -> Vec<ScopeRule> {
        self.session_agents
            .iter()
            .map(|agent| ScopeRule {
                glob: format!("{}/**", agent.name),
                scope: agent.scope,
            })
            .collect()
    }

    pub fn source_named(&self, name: &str) -> Option<Source> {
        if let Some(source) = self.source(name) {
            return Some(source.clone());
        }
        if name == SESSIONS {
            Some(self.sessions_source())
        } else {
            None
        }
    }

    pub fn indexed_sources(&self) -> Vec<Source> {
        let mut sources = self.sources.clone();
        if !sources.iter().any(|source| source.name == SESSIONS) {
            sources.push(self.sessions_source());
        }
        sources
    }
}

impl Source {
    /// The scope the server set for this file, which its frontmatter cannot change
    pub fn forced_scope(&self, path: impl AsRef<Path>) -> Option<Scope> {
        let rel = self.rel(path);
        self.forced_scopes
            .iter()
            .find(|rule| glob_matches(&rule.glob, &rel))
            .map(|rule| rule.scope)
    }

    pub fn scope_for(&self, path: impl AsRef<Path>) -> Scope {
        let rel = self.rel(path);
        for rule in &self.scope_rules {
            if glob_matches(&rule.glob, &rel) {
                return rule.scope;
            }
        }
        self.scope
    }

    /// The docs of a repository, where `scope: api` is a word of that repository and no typing mistake
    pub fn is_repo(&self) -> bool {
        self.read_only && !self.ui_writable && self.project.is_some()
    }

    pub fn rel(&self, path: impl AsRef<Path>) -> String {
        let path = path.as_ref();
        normalize_rel(path.strip_prefix(&self.path).unwrap_or(path))
    }

    pub fn matches_rel(&self, rel: &str) -> bool {
        file_glob_matches(&self.glob, rel)
    }
}

pub fn load(path: impl AsRef<Path>) -> Result<Config> {
    let path = path.as_ref();
    let text =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    parse(&text).with_context(|| format!("invalid config {}", path.display()))
}

pub fn parse(text: &str) -> Result<Config> {
    let mut config: Config = toml::from_str(text)?;
    config.validate()?;
    // A sessions source the owner wrote out holds the same forced scopes as the built-in one
    let forced = config.agent_scopes();
    for source in &mut config.sources {
        if source.name == SESSIONS {
            source.forced_scopes.clone_from(&forced);
        }
    }
    config.extract.lock_under(&config.data_dir);
    Ok(config)
}

impl Config {
    fn validate(&self) -> Result<()> {
        require_path("vault", &self.vault)?;
        require_path("data_dir", &self.data_dir)?;
        if self.audio.timeout_seconds == 0 {
            bail!("audio timeout_seconds must be above zero");
        }
        if let Some(net) = self
            .server
            .trusted_networks
            .iter()
            .find(|net| net.is_everyone())
        {
            bail!(
                "server trusted_networks: {net} is every address, so anyone who reaches the server would need no token. List your own networks, such as 100.64.0.0/10"
            );
        }
        if !self.server.trusted_networks.is_empty()
            && !self.ui.remote_user_proxies.is_empty()
            && self.server.hosts.is_empty()
        {
            bail!(
                "server hosts is missing: with trusted_networks behind a proxy in [ui] remote_user_proxies, list the host names the proxy serves brain under, such as [server] hosts = [\"brain.example.com\"]. A trusted caller's request must name one of them"
            );
        }
        for (i, source) in self.sources.iter().enumerate() {
            if source.name.is_empty() {
                bail!("source name is missing");
            }
            require_path(&format!("source {}", source.name), &source.path)?;
            if source.glob.is_empty() {
                bail!("source {}: glob is missing", source.name);
            }
            if self.sources[..i]
                .iter()
                .any(|other| other.name == source.name)
            {
                bail!("duplicate source name {}", source.name);
            }
            for rule in &source.scope_rules {
                if rule.glob.is_empty() {
                    bail!("source {}: scope rule glob is missing", source.name);
                }
            }
        }
        for (i, agent) in self.session_agents.iter().enumerate() {
            let name = agent.name.as_str();
            let slug = !name.is_empty()
                && name.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'
                });
            if !slug {
                bail!("session agent {name:?}: a name is lower case letters, digits, - and _");
            }
            if RESERVED_AGENTS.contains(&name) {
                bail!("session agent {name} is a name brain uses itself");
            }
            if self.session_agents[..i]
                .iter()
                .any(|other| other.name == name)
            {
                bail!("duplicate session agent {name}");
            }
        }
        if self.distill.model.trim().is_empty() {
            bail!("distill model is missing");
        }
        if self.distill.base_url.trim().is_empty() {
            bail!("distill base_url is missing");
        }
        if self.distill.prompt_tokens == 0 {
            bail!("distill prompt_tokens must be greater than 0");
        }
        let daily = &self.daily;
        if !daily.folder.trim_matches('/').contains('/') {
            bail!("daily folder must be <source>/<folder>");
        }
        let mut seen = vec![daily.folder.trim_matches('/')];
        for folder in &daily.extra_folders {
            let folder = folder.trim_matches('/');
            if !folder.contains('/') {
                bail!("daily extra_folders {folder:?} must be <source>/<folder>");
            }
            if seen.contains(&folder) {
                bail!("daily extra_folders names {folder} twice, or it is the daily folder");
            }
            seen.push(folder);
        }
        let format = &daily.format;
        if ["YYYY", "MM", "DD"]
            .iter()
            .any(|part| !format.contains(part))
            || !is_note_name(format)
            || format.contains('/')
            || format.matches('*').count() > 1
        {
            bail!("daily format needs YYYY, MM and DD, at most one *, no / and a .md end");
        }
        Ok(())
    }
}

fn require_path(what: &str, path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        bail!("{what} path is missing");
    }
    Ok(())
}

fn normalize_rel(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string()
}

// ponytail: prefix and /** only, glob crate if rules need * or {a,b}
fn glob_matches(pattern: &str, path: &str) -> bool {
    let pattern = pattern.replace('\\', "/");
    if let Some(prefix) = pattern.strip_suffix("/**") {
        path == prefix || path.starts_with(&format!("{prefix}/"))
    } else {
        path == pattern
    }
}

fn file_glob_matches(pattern: &str, rel: &str) -> bool {
    let rel = normalize_rel(Path::new(rel));
    if rel
        .split('/')
        .any(|part| part.starts_with('.') && part != ".")
    {
        return false;
    }
    if pattern == "**/*.md" {
        is_note_name(&rel)
    } else if pattern == "*.md" {
        is_note_name(&rel) && !rel.contains('/')
    } else {
        glob_matches(pattern, &rel)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    const SAMPLE: &str = include_str!("../brain.toml.example");

    #[test]
    fn the_cuda_batch_cap_follows_the_arena_share() {
        for vram_mb in [3072, 4096] {
            let gpu = Gpu {
                vram_mb,
                embed_batch: 32,
                ..Gpu::default()
            };
            let arena_mb = gpu.embed_mb();
            let cap = batch_cap(gpu.embed_bytes()).expect("one window fits");
            let used = FIXED_MB + u64::try_from(cap).unwrap() * WINDOW_MB;
            assert!(used <= arena_mb, "at {vram_mb}: {used} of {arena_mb}");
            assert_eq!(gpu.embed_group(), 32.min(cap));
        }
        assert!(batch_cap(Gpu::default().embed_bytes()).unwrap() >= 32);
        assert!(batch_cap(usize::try_from(FIXED_MB * 1024 * 1024).unwrap()).is_none());
    }

    /// The sample with its commented example sources turned on
    fn sample_with_examples() -> String {
        let mut text = SAMPLE.to_string();
        let block = SAMPLE
            .split_once("# More sources")
            .expect("the sample shows more sources")
            .1
            .lines()
            .skip(1)
            .take_while(|line| line.starts_with('#'));
        for line in block {
            text.push_str(line.strip_prefix("# ").unwrap_or(""));
            text.push('\n');
        }
        text
    }

    fn err(text: &str) -> String {
        format!("{:#}", parse(text).unwrap_err())
    }

    #[test]
    fn each_default_arena_holds_its_weights_on_the_card() {
        let gpu = Gpu::default();
        // The int8 weights and the 262,144 x 768 token table dequantized to fp32
        let embed_weights = mb_to_bytes(300) + 262_144 * 768 * 4;
        assert!(gpu.embed_bytes() > embed_weights, "{}", gpu.embed_bytes());
        assert!(
            gpu.rerank_bytes() > mb_to_bytes(1060),
            "{}",
            gpu.rerank_bytes()
        );
        assert_eq!(
            gpu.embed_bytes() + gpu.rerank_bytes(),
            mb_to_bytes(gpu.vram_mb)
        );
    }

    #[test]
    fn the_cuda_batch_is_capped_by_the_embedder_arena_share() {
        assert_eq!(Gpu::default().embed_batch, 8);
        let wide = Gpu {
            embed_batch: 32,
            ..Gpu::default()
        };
        assert_eq!(wide.embed_group(), 32);
        let small = Gpu {
            vram_mb: 800,
            ..wide
        };
        let group = small.embed_group();
        assert!(group < 32, "{group}");
        let room = small.embed_mb() - 300;
        assert!(u64::try_from(group).unwrap() * 8 <= room);
        assert!(u64::try_from(group + 1).unwrap() * 8 > room);
        let tiny = Gpu {
            vram_mb: 100,
            ..Gpu::default()
        };
        assert_eq!(tiny.embed_group(), 1);
        let asked = Gpu {
            embed_batch: 4,
            ..Gpu::default()
        };
        assert_eq!(asked.embed_group(), 4);
    }

    #[test]
    fn extract_falls_back_to_the_m1_defaults() {
        let cfg = parse(
            r#"
vault = "/v"
data_dir = "/d"
[[sources]]
name = "vault"
path = "/v"
glob = "**/*.md"
scope = "global"
read_only = false
"#,
        )
        .unwrap();
        assert_eq!(cfg.extract.ollama_url(), DEFAULT_OLLAMA_URL);
        assert_eq!(cfg.extract.caption_model(), DEFAULT_CAPTION_MODEL);

        let blank = Extract {
            ollama_url: Some("  ".into()),
            caption_model: Some(String::new()),
            ..Extract::default()
        };
        assert_eq!(blank.ollama_url(), DEFAULT_OLLAMA_URL);
        assert_eq!(blank.caption_model(), DEFAULT_CAPTION_MODEL);
    }

    #[test]
    fn mcp_groups_default_to_all_and_an_unknown_group_fails_the_load() {
        let base = r#"
vault = "/v"
data_dir = "/d"
sources = []
"#;
        assert_eq!(parse(base).unwrap().mcp.tools, ToolGroup::ALL.to_vec());
        assert_eq!(
            parse(&format!("{base}[mcp]\n")).unwrap().mcp.tools,
            ToolGroup::ALL.to_vec()
        );
        assert_eq!(
            parse(&format!("{base}[mcp]\ntools = []\n"))
                .unwrap()
                .mcp
                .tools,
            Vec::<ToolGroup>::new()
        );
        assert_eq!(
            parse(&format!("{base}[mcp]\ntools = [\"query\", \"code\"]\n"))
                .unwrap()
                .mcp
                .tools,
            vec![ToolGroup::Query, ToolGroup::Code]
        );
        let message = err(&format!("{base}[mcp]\ntools = [\"tasks\", \"notes\"]\n"));
        assert!(message.contains("notes"), "{message}");
        assert!(
            message.contains("`tasks`, `query`, `owner`, `code`, `reviews`"),
            "{message}"
        );
    }

    #[test]
    fn the_reranker_defaults_to_the_built_in_model_and_a_bad_value_fails_the_load() {
        let base = "vault = \"/v\"\ndata_dir = \"/d\"\nsources = []\n";
        for text in [base.to_string(), format!("{base}[search]\n")] {
            let search = parse(&text).unwrap().search;
            assert_eq!(search.reranker, None);
            assert_eq!(search.reranker(), RerankModel::built_in());
            assert_eq!(
                search.reranker().spec(),
                "jinaai/jina-reranker-v2-base-multilingual"
            );
        }

        let hub = parse(&format!(
            "{base}[search]\nreranker = \"onnx-community/bge-reranker-v2-m3-ONNX:onnx/model.onnx\"\n"
        ))
        .unwrap();
        assert_eq!(
            hub.search.reranker(),
            RerankModel::Hub {
                repo: "onnx-community/bge-reranker-v2-m3-ONNX".into(),
                file: Some("onnx/model.onnx".into())
            }
        );

        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("not-there");
        let local = parse(&format!(
            "{base}[search]\nreranker = \"{}\"\n",
            folder.display()
        ))
        .unwrap();
        assert_eq!(
            local.search.reranker(),
            RerankModel::Dir {
                dir: folder,
                file: None
            }
        );

        for bad in ["bge-reranker-v2-m3", "a/b/c", "owner/name:", ""] {
            let message = err(&format!("{base}[search]\nreranker = \"{bad}\"\n"));
            assert!(
                message.contains("give a hub repo as owner/name or a model folder")
                    || message.contains("no file after the `:`"),
                "{bad}: {message}"
            );
        }
        let message = err(&format!("{base}[search]\nreranker = 3\n"));
        assert!(message.contains("reranker"), "{message}");
    }

    #[test]
    fn a_session_agent_has_a_slug_name_no_reserved_one_and_no_twin() {
        let with = |table: &str| format!("{SAMPLE}\n{table}\n");
        let cfg = parse(&with(
            "[[session_agents]]\nname = \"screen\"\nscope = \"personal\"",
        ))
        .unwrap();
        assert_eq!(cfg.session_agent("screen").unwrap().scope, Scope::Personal);
        assert!(cfg.session_agent("claude").is_none());
        assert_eq!(parse(SAMPLE).unwrap().session_agents.len(), 0);

        for (name, why) in [
            ("claude", "uses itself"),
            ("writes", "uses itself"),
            ("locomo", "uses itself"),
            ("Screen", "lower case"),
            ("my/agent", "lower case"),
            ("", "lower case"),
        ] {
            let message = err(&with(&format!(
                "[[session_agents]]\nname = \"{name}\"\nscope = \"personal\""
            )));
            assert!(message.contains(why), "{name}: {message}");
        }
        // A sessions source the owner wrote out gets the same forced scopes as the built-in one
        let own = with(
            "[[sources]]\nname = \"sessions\"\npath = \"/srv/data/brain/raw\"\nglob = \"**/*.md\"\nscope = \"project\"\nread_only = true\n\n[[session_agents]]\nname = \"screen\"\nscope = \"personal\"",
        );
        let own = parse(&own).unwrap();
        for source in [own.source(SESSIONS).unwrap().clone(), cfg.sessions_source()] {
            assert_eq!(
                source.forced_scope(source.path.join("screen/2026-12/a.md")),
                Some(Scope::Personal)
            );
            assert_eq!(
                source.forced_scope(source.path.join("claude/2026-12/a.md")),
                None
            );
            assert_eq!(
                source.forced_scope(source.path.join("screenshots/a.md")),
                None
            );
        }

        let twice = "[[session_agents]]\nname = \"screen\"\nscope = \"personal\"\n[[session_agents]]\nname = \"screen\"\nscope = \"global\"";
        assert!(err(&with(twice)).contains("duplicate session agent screen"));
        assert!(err(&with("[[session_agents]]\nname = \"screen\"")).contains("scope"));
    }

    #[test]
    fn sample_config_parses() {
        let cfg = parse(SAMPLE).unwrap();
        assert_eq!(cfg.vault, PathBuf::from("/srv/data/brain/vault"));
        assert_eq!(cfg.data_dir, PathBuf::from("/srv/data/brain"));
        assert_eq!(cfg.sources.len(), 1);
        assert_eq!(cfg.gpu.yield_lock, None);
        assert_eq!(cfg.extract.ollama_url(), "http://localhost:11434");
        assert_eq!(cfg.extract.caption_model(), "qwen3-vl:4b-instruct");

        let vault = cfg.source("vault").unwrap();
        assert!(!vault.read_only);
        assert_eq!(vault.scope, Scope::Global);
        assert_eq!(vault.glob, "**/*.md");

        assert_eq!(cfg.distill.provider, DistillProvider::Openai);
        assert_eq!(cfg.distill.model, "qwen3-vl:4b-instruct");
        assert_eq!(cfg.distill.base_url, "http://localhost:11434");
        assert_eq!(cfg.distill.prompt_tokens, 4000);
    }

    #[test]
    fn sample_example_sources_parse_once_uncommented() {
        let cfg = parse(&sample_with_examples()).unwrap();
        assert_eq!(cfg.sources.len(), 3);
        let notes = cfg.source("notes").unwrap();
        assert!(notes.read_only);
        assert_eq!(notes.scope, Scope::Personal);
        assert_eq!(
            notes.url_template.as_deref(),
            Some("https://notes.example.com/{path}")
        );

        let blog = cfg.source("blog").unwrap();
        assert!(blog.read_only);
        assert_eq!(blog.scope, Scope::Global);
        assert_eq!(
            blog.url_template.as_deref(),
            Some("https://blog.example.com/{path}")
        );
        assert_eq!(blog.project, None);
    }

    #[test]
    fn distill_table_overrides_the_m1_defaults() {
        let cfg = parse(
            r#"
            vault = "/v"
            data_dir = "/d"
            sources = []
            [distill]
            provider = "anthropic-batch"
            model = "claude-haiku-5-5"
            base_url = "https://api.anthropic.com"
            prompt_tokens = 3500
            "#,
        )
        .unwrap();
        assert_eq!(cfg.distill.provider, DistillProvider::AnthropicBatch);
        assert_eq!(cfg.distill.model, "claude-haiku-5-5");
        assert_eq!(cfg.distill.base_url, "https://api.anthropic.com");
        assert_eq!(cfg.distill.prompt_tokens, 3500);
    }

    #[test]
    fn distill_prompt_tokens_must_be_positive() {
        let msg = err(r#"
            vault = "/v"
            data_dir = "/d"
            sources = []
            [distill]
            prompt_tokens = 0
            "#);
        assert!(msg.contains("prompt_tokens"), "{msg}");
    }

    #[test]
    fn sample_config_sets_up_whisper() {
        let audio = parse(SAMPLE).unwrap().audio;
        assert_eq!(audio.whisper, "whisper-cli");
        assert_eq!(
            audio.model,
            Some(PathBuf::from(
                "/srv/data/brain/models/ggml-large-v3-turbo.bin"
            ))
        );
        assert_eq!(audio.language, "auto");
        assert_eq!(audio.ffmpeg, "ffmpeg");
    }

    #[test]
    fn audio_defaults_to_off() {
        let audio = parse("vault = \"/v\"\ndata_dir = \"/d\"\nsources = []\n")
            .unwrap()
            .audio;
        assert_eq!(audio, Audio::default());
        assert_eq!(audio.model, None);
        assert_eq!(audio.timeout().as_secs(), 1800);
    }

    #[test]
    fn a_zero_audio_timeout_is_an_error() {
        let msg =
            err("vault = \"/v\"\ndata_dir = \"/d\"\nsources = []\n[audio]\ntimeout_seconds = 0\n");
        assert!(msg.contains("timeout_seconds"), "{msg}");
    }

    #[test]
    fn per_path_scope_rules_resolve() {
        let notes = parse(&sample_with_examples())
            .unwrap()
            .source("notes")
            .unwrap()
            .clone();
        assert_eq!(notes.scope_for("money/holdings.md"), Scope::Finance);
        assert_eq!(notes.scope_for("money/stocks/a.md"), Scope::Finance);
        assert_eq!(notes.scope_for("journal/2026-01-01.md"), Scope::Personal);
        assert_eq!(notes.scope_for("research/foo.md"), Scope::Personal);
        assert_eq!(notes.scope_for("moneys/other.md"), Scope::Personal);
        assert_eq!(
            notes.scope_for("/srv/data/notes/money/holdings.md"),
            Scope::Finance
        );
    }

    #[test]
    fn optional_project_is_kept() {
        let cfg = parse(
            r#"
            vault = "/v"
            data_dir = "/d"
            [[sources]]
            name = "shop-docs"
            path = "/repos/shop"
            glob = "**/*.md"
            scope = "project"
            project = "shop"
            read_only = true
            "#,
        )
        .unwrap();
        let source = &cfg.sources[0];
        assert_eq!(source.project.as_deref(), Some("shop"));
        assert_eq!(source.scope_for("docs/DESIGN.md"), Scope::Project);
    }

    #[test]
    fn remote_user_proxies_match_their_addresses_and_ranges_and_trust_none_by_default() {
        let none = parse("vault = \"/v\"\ndata_dir = \"/d\"\nsources = []\n").unwrap();
        assert_eq!(none.ui.remote_user_proxies, Vec::new());
        let cfg = parse(
            r#"
            vault = "/v"
            data_dir = "/d"
            sources = []
            [ui]
            remote_user_proxies = ["10.0.0.5", "172.18.0.0/16", "fd00::/8"]
            "#,
        )
        .unwrap();
        let trusted = |ip: &str| {
            let ip = ip.parse().unwrap();
            cfg.ui
                .remote_user_proxies
                .iter()
                .any(|net| net.contains(ip))
        };
        assert!(trusted("10.0.0.5"));
        assert!(!trusted("10.0.0.6"));
        assert!(trusted("172.18.200.3"));
        assert!(trusted("::ffff:172.18.0.2"));
        assert!(!trusted("172.19.0.2"));
        assert!(trusted("fd12::1"));
        assert!(!trusted("fe80::1"));
        assert!(!trusted("::ffff:10.0.0.6"));
        let any = parse(
            "vault = \"/v\"\ndata_dir = \"/d\"\nsources = []\n[ui]\nremote_user_proxies = [\"0.0.0.0/0\"]\n",
        )
        .unwrap();
        assert!(any.ui.remote_user_proxies[0].contains("203.0.113.9".parse().unwrap()));
        for bad in ["10.0.0.0/33", "fd00::/129", "example.com", "10.0.0.0/x"] {
            let msg = err(&format!(
                "vault = \"/v\"\ndata_dir = \"/d\"\nsources = []\n[ui]\nremote_user_proxies = [\"{bad}\"]\n"
            ));
            assert!(msg.contains("not an address or a CIDR range"), "{msg}");
        }
    }

    #[test]
    fn trusted_networks_are_empty_by_default_and_know_a_private_range_from_a_public_one() {
        let none = parse("vault = \"/v\"\ndata_dir = \"/d\"\nsources = []\n").unwrap();
        assert_eq!(none.server.trusted_networks, Vec::new());
        let cfg = parse(
            "vault = \"/v\"\ndata_dir = \"/d\"\nsources = []\n[server]\ntrusted_networks = [\"100.64.0.0/10\", \"203.0.113.9\"]\n",
        )
        .unwrap();
        let nets = &cfg.server.trusted_networks;
        assert!(nets[0].contains("100.101.102.103".parse().unwrap()));
        assert!(!nets[0].contains("100.128.0.1".parse().unwrap()));
        assert_eq!(nets[0].to_string(), "100.64.0.0/10");
        assert_eq!(nets[1].to_string(), "203.0.113.9/32");

        let private = |net: &str| Net::try_from(net.to_string()).unwrap().is_private();
        for net in [
            "10.0.0.0/8",
            "10.1.2.3",
            "172.16.0.0/12",
            "172.31.0.0/16",
            "192.168.1.0/24",
            "100.64.0.0/10",
            "100.101.102.103",
            "127.0.0.1",
            "::1",
            "fd7a:115c:a1e0::/48",
            "fe80::/10",
            "::ffff:10.0.0.1",
        ] {
            assert!(private(net), "{net}");
        }
        // A range wider than a private one reaches public addresses
        for net in [
            "0.0.0.0/0",
            "10.0.0.0/7",
            "172.16.0.0/11",
            "172.32.0.1",
            "100.64.0.0/9",
            "100.128.0.1",
            "203.0.113.9",
            "::/0",
            "2001:db8::/32",
            "fc00::/6",
        ] {
            assert!(!private(net), "{net}");
        }
        let msg = err(
            "vault = \"/v\"\ndata_dir = \"/d\"\nsources = []\n[server]\ntrusted_networks = [\"tailnet\"]\n",
        );
        assert!(msg.contains("not an address or a CIDR range"), "{msg}");

        // A network that is everyone fails the load, and a public one that is not loads
        for everyone in ["0.0.0.0/0", "::/0", "10.9.8.7/0"] {
            let msg = err(&format!(
                "vault = \"/v\"\ndata_dir = \"/d\"\nsources = []\n[server]\ntrusted_networks = [\"100.64.0.0/10\", \"{everyone}\"]\n"
            ));
            assert!(msg.contains("is every address"), "{everyone}: {msg}");
        }
        parse(
            "vault = \"/v\"\ndata_dir = \"/d\"\nsources = []\n[server]\ntrusted_networks = [\"0.0.0.0/1\"]\nhosts = [\"brain.example.com\"]\n",
        )
        .unwrap();

        // Behind a listed proxy the server must know its own names
        let behind = |server: &str| {
            format!(
                "vault = \"/v\"\ndata_dir = \"/d\"\nsources = []\n[ui]\nremote_user_proxies = [\"10.0.0.5\"]\n[server]\n{server}\n"
            )
        };
        let msg = err(&behind("trusted_networks = [\"100.64.0.0/10\"]"));
        assert!(
            msg.contains("server hosts is missing") && msg.contains("brain.example.com"),
            "{msg}"
        );
        parse(&behind(
            "trusted_networks = [\"100.64.0.0/10\"]\nhosts = [\"brain.example.com\"]",
        ))
        .unwrap();
        parse(&behind("")).unwrap();

        let net = |net: &str| Net::try_from(net.to_string()).unwrap();
        assert!(net("127.0.0.0/8").holds_loopback() && net("127.9.0.0/16").holds_loopback());
        assert!(net("::1").holds_loopback() && net("0.0.0.0/1").holds_loopback());
        assert!(!net("100.64.0.0/10").holds_loopback() && !net("fd00::/8").holds_loopback());
        assert!(net("100.64.0.0/10").overlaps(&net("100.64.0.99")));
        assert!(net("100.64.0.99").overlaps(&net("100.64.0.0/10")));
        assert!(!net("100.64.0.0/10").overlaps(&net("172.18.0.0/16")));
    }

    #[test]
    fn unknown_field_is_an_error() {
        let msg = err(r#"
            vault = "/v"
            data_dir = "/d"
            extra = true
            sources = []
            "#);
        assert!(msg.contains("unknown field"), "{msg}");
        assert!(msg.contains("extra"), "{msg}");
    }

    #[test]
    fn missing_path_is_an_error() {
        let msg = err(r#"
            vault = "/v"
            data_dir = "/d"
            [[sources]]
            name = "notes"
            glob = "**/*.md"
            scope = "personal"
            read_only = true
            "#);
        assert!(msg.contains("missing field"), "{msg}");
        assert!(msg.contains("path"), "{msg}");
    }

    #[test]
    fn empty_path_is_an_error() {
        let msg = err(r#"
            vault = "/v"
            data_dir = "/d"
            [[sources]]
            name = "notes"
            path = ""
            glob = "**/*.md"
            scope = "personal"
            read_only = true
            "#);
        assert!(msg.contains("path is missing"), "{msg}");
    }

    #[test]
    fn unknown_scope_is_an_error() {
        let msg = err(r#"
            vault = "/v"
            data_dir = "/d"
            [[sources]]
            name = "notes"
            path = "/n"
            glob = "**/*.md"
            scope = "secret"
            read_only = true
            "#);
        assert!(msg.contains("unknown variant"), "{msg}");
        assert!(msg.contains("secret"), "{msg}");
        assert!(msg.contains("global"), "{msg}");
    }

    #[test]
    fn load_reads_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("brain.toml");
        fs::write(&path, SAMPLE).unwrap();
        let cfg = load(&path).unwrap();
        assert!(cfg.source("vault").is_some());
    }

    #[test]
    fn glob_matches_directory_prefix() {
        assert!(glob_matches("investment/**", "investment"));
        assert!(glob_matches("investment/**", "investment/a.md"));
        assert!(glob_matches("investment/**", "investment/a/b.md"));
        assert!(!glob_matches("investment/**", "investments/a.md"));
        assert!(!glob_matches("investment/**", "other/investment/a.md"));
        assert!(glob_matches("exact.md", "exact.md"));
        assert!(!glob_matches("exact.md", "other.md"));
    }

    #[test]
    fn source_glob_matches_markdown_files() {
        let source = parse(SAMPLE).unwrap().source("vault").unwrap().clone();
        assert!(source.matches_rel("journal/a.md"));
        assert!(source.matches_rel("a.md"));
        assert!(!source.matches_rel("a.txt"));
        assert!(!source.matches_rel(".obsidian/a.md"));
        assert!(!source.matches_rel("journal/.hidden.md"));
    }

    #[test]
    fn indexed_sources_adds_the_session_archive() {
        let cfg = parse(SAMPLE).unwrap();
        let sources = cfg.indexed_sources();
        assert_eq!(cfg.sources.len(), 1);
        assert_eq!(sources.len(), 2);
        let sessions = sources
            .iter()
            .find(|source| source.name == SESSIONS)
            .unwrap();
        assert_eq!(sessions.path, PathBuf::from("/srv/data/brain/raw"));
        assert!(sessions.read_only);
        assert_eq!(sessions.scope, Scope::Project);
        assert_eq!(sessions.glob, "**/*.md");
        assert!(cfg.source_named(SESSIONS).is_some());
        assert!(is_session_archive("sessions/claude/2026-10/id.md"));
        assert!(!is_session_archive("vault/sessions/claude/id.md"));
    }
}
