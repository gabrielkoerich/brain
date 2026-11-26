//! The code map eval runs each task in a fresh worktree at its base commit, per arm and rep, through
//! `claude -p` in the sandbox. The arms `off`, `tools` and `on` are values of `BRAIN_CODE_MAP`

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsString;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use std::{env, fs};

use anyhow::{Context as _, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ml::jail;

pub const ARMS: [&str; 3] = ["off", "tools", "on"];
const CODE_TOOLS: [&str; 4] = ["code_map", "code_where", "code_refs", "code_related"];
/// A code tool call is ignored when one of the next calls looks up the same name by grep
const FOLLOW: usize = 3;
const PROMPT_TAIL: &str = "\n\nWork in the current directory, which is the repository at the commit before this change. \
     Make the change and stop. Do not commit, push or open a pull request.";
/**
 * The issue text an agent reads comes from a repository, so the agent may run no command it
 * picks. `cargo` and `just` run the repo's own build and test files, `bun test` and `tsc` serve a
 * TypeScript task, and git takes fixed forms, since `--output` writes a file anywhere. What these
 * run is still the agent's code, which is why the agent runs in the sandbox
 **/
const SHELL_TOOLS: [&str; 6] = [
    "cargo *",
    "just *",
    "bun test *",
    "tsc *",
    "git status",
    "git log --oneline",
];
/// The credentials the agent itself needs, to reach the model and brain
const AGENT_ENV: [&str; 3] = [
    "ANTHROPIC_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "BRAIN_TOKEN",
];
const POLL: Duration = Duration::from_millis(100);
/// How long the output pipes may stay open after the child ends, held by a grandchild
const DRAIN: Duration = Duration::from_secs(10);
const INDEX_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub repo: String,
    pub base: String,
    pub fix: String,
    #[serde(default)]
    pub lang: String,
    pub title: String,
    pub issue: Option<u64>,
    #[serde(default)]
    pub overlay: Vec<String>,
    pub check: String,
    pub lines: u64,
}

/// One run of one task in one arm, as one JSON line of the results file
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the flags are columns of a results file, read by the table and by people"
)]
pub struct Record {
    pub task: String,
    pub lang: String,
    pub arm: String,
    pub rep: u32,
    pub model: String,
    pub wall_s: f64,
    pub tool_calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub turns: u64,
    pub cost_usd: f64,
    pub agent_ok: bool,
    pub denied: Vec<String>,
    pub code_calls: u64,
    pub code_by_tool: BTreeMap<String, u64>,
    pub code_ignored: u64,
    pub code_offered: bool,
    pub map_injected: bool,
    pub timed_out: bool,
    pub success: bool,
    pub check_tail: String,
}

pub struct TasksArgs {
    pub file: PathBuf,
    pub repo: PathBuf,
    pub branch: String,
    /// Globs of test files
    pub tests: Vec<String>,
    /// Test paths that contain one of these are skipped
    pub skip: Vec<String>,
    /// The check per test file, with `{path}` and `{stem}`
    pub check: String,
    pub lang: String,
    pub scan: u32,
    pub limit: usize,
    pub max_lines: u64,
}

pub struct RunArgs {
    pub file: PathBuf,
    pub tasks: Vec<String>,
    pub arms: Vec<String>,
    pub reps: u32,
    pub model: String,
    pub brain: PathBuf,
    pub state: PathBuf,
    pub timeout: Duration,
    pub check_timeout: Duration,
    pub budget: f64,
    /// A results file to resume
    pub out: Option<PathBuf>,
}

fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .context("run git")?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `~/` expanded, since tasks.json keeps the home folder as `~` so it names no owner
fn expand(path: &str, home: &Path) -> PathBuf {
    path.strip_prefix("~/")
        .map_or_else(|| PathBuf::from(path), |rest| home.join(rest))
}

/// Python's fnmatch: `*` matches any run, `/` included, and `?` one character
fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, t));
                p += 1;
            }
            Some(&c) if c == '?' || c == text[t] => {
                p += 1;
                t += 1;
            }
            _ => {
                let Some((sp, st)) = star else {
                    return false;
                };

                p = sp + 1;
                t = st + 1;
                star = Some((sp, st + 1));
            }
        }
    }

    pattern[p..].iter().all(|&c| c == '*')
}

fn read_tasks(file: &Path) -> Result<Vec<Task>> {
    match fs::read_to_string(file) {
        Ok(text) => {
            serde_json::from_str(&text).with_context(|| format!("parse {}", file.display()))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(vec![]),
        Err(err) => Err(err).with_context(|| format!("read {}", file.display())),
    }
}

/// Adds real tasks from a repo's history: commits on the branch that changed a test file, small enough
pub fn build_tasks(args: &TasksArgs, out: &mut impl Write) -> Result<()> {
    let home = jail::home()?;
    let repo = args
        .repo
        .canonicalize()
        .with_context(|| format!("resolve {}", args.repo.display()))?;
    let name = repo
        .file_name()
        .context("the repo path has no name")?
        .to_string_lossy()
        .to_string();
    // The home folder is kept as ~, so the file names no owner
    let shown = repo.strip_prefix(&home).map_or_else(
        |_| repo.display().to_string(),
        |rel| format!("~/{}", rel.display()),
    );
    let mut tasks = read_tasks(&args.file)?;
    let known: HashSet<String> = tasks.iter().map(|task| task.id.clone()).collect();
    let log = git(
        &repo,
        &[
            "log",
            "--first-parent",
            &args.branch,
            "--format=%H%x09%s",
            &format!("-n{}", args.scan),
        ],
    )?;
    let number = Regex::new(r"\(#(\d+)\)$").expect("a valid regex");
    let mut added = 0;
    for line in log.lines() {
        let Some((sha, subject)) = line.split_once('\t') else {
            continue;
        };

        let id = format!("{name}-{}", sha.get(..7).unwrap_or(sha));
        if known.contains(&id) || added >= args.limit {
            continue;
        }

        let stat = git(&repo, &["show", "--numstat", "--format=", sha])?;
        let files: Vec<Vec<&str>> = stat
            .lines()
            .map(|row| row.split('\t').collect::<Vec<_>>())
            .filter(|cols| cols.len() == 3)
            .collect();
        let tests: Vec<String> = files
            .iter()
            .map(|cols| cols[2])
            .filter(|path| args.tests.iter().any(|g| glob_match(g, path)))
            .filter(|path| {
                !args
                    .skip
                    .iter()
                    .any(|s| !s.is_empty() && path.contains(s.as_str()))
            })
            .map(str::to_string)
            .collect();
        let churn: u64 = files
            .iter()
            .filter_map(|cols| Some(cols[0].parse::<u64>().ok()? + cols[1].parse::<u64>().ok()?))
            .sum();
        if tests.is_empty() || churn > args.max_lines {
            continue;
        }

        let checks: Vec<String> = tests
            .iter()
            .map(|test| {
                let stem = Path::new(test)
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                args.check.replace("{path}", test).replace("{stem}", &stem)
            })
            .collect();
        writeln!(
            out,
            "{id}: {} ({churn} lines, {} test files)",
            subject.chars().take(70).collect::<String>(),
            tests.len()
        )?;
        tasks.push(Task {
            id,
            repo: shown.clone(),
            base: format!("{sha}^"),
            fix: sha.to_string(),
            lang: args.lang.clone(),
            title: subject.to_string(),
            issue: number.captures(subject).and_then(|c| c[1].parse().ok()),
            overlay: tests,
            check: checks.join(" && "),
            lines: churn,
        });
        added += 1;
    }
    fs::write(
        &args.file,
        format!("{}\n", serde_json::to_string_pretty(&tasks)?),
    )
    .with_context(|| format!("write {}", args.file.display()))
}

/// The bare tool name when it is a brain code tool, from `mcp__brain__code_where` and the like
fn code_name(tool: &str) -> Option<&str> {
    let short = tool.rsplit("__").next().unwrap_or(tool);
    (tool.starts_with("mcp__") && CODE_TOOLS.contains(&short)).then_some(short)
}

/// A grep, glob or shell search for `name` in a later tool call
fn looked_up(name: &str, (tool, payload): &(String, Value)) -> bool {
    let field = |key: &str| match payload.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    };
    match tool.as_str() {
        "Grep" => field("pattern").contains(name),
        "Bash" => {
            let command = field("command");
            let search = Regex::new(r"\b(rg|grep|ag|ack|git grep)\b").expect("a valid regex");
            command.contains(name) && search.is_match(&command)
        }
        _ => false,
    }
}

fn number(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// Tool calls, tokens and code map use from a `claude -p --output-format stream-json` run
fn measure(events: &[Value], record: &mut Record) {
    let mut calls: Vec<(String, Value)> = Vec::new();
    let mut result = &Value::Null;
    for event in events {
        match event.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                let blocks = event
                    .pointer("/message/content")
                    .and_then(Value::as_array)
                    .map_or(&[][..], Vec::as_slice);
                for block in blocks {
                    if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                        let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                        let input = block.get("input").cloned().unwrap_or(json!({}));
                        calls.push((name.to_string(), input));
                    }
                }
            }
            Some("result") => result = event,
            _ => {}
        }
    }
    let usage = result.get("usage").unwrap_or(&Value::Null);
    for (i, (tool, payload)) in calls.iter().enumerate() {
        let Some(short) = code_name(tool) else {
            continue;
        };

        record.code_calls += 1;
        *record.code_by_tool.entry(short.to_string()).or_default() += 1;
        let name = payload
            .get("name")
            .or_else(|| payload.get("symbol"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty());
        let mut later = calls[i + 1..]
            .iter()
            .filter(|(tool, _)| code_name(tool).is_none())
            .take(FOLLOW);
        if let Some(name) = name
            && later.any(|call| looked_up(name, call))
        {
            record.code_ignored += 1;
        }
    }
    record.tool_calls = u64::try_from(calls.len()).unwrap_or(u64::MAX);
    record.input_tokens = number(usage, "input_tokens")
        + number(usage, "cache_creation_input_tokens")
        + number(usage, "cache_read_input_tokens");
    record.output_tokens = number(usage, "output_tokens");
    record.turns = number(result, "num_turns");
    record.cost_usd = result
        .get("total_cost_usd")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    record.agent_ok = result.get("subtype").and_then(Value::as_str) == Some("success")
        && !result
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    record.denied = result
        .get("permission_denials")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(|denial| {
            let shown = denial
                .pointer("/tool_input/command")
                .or_else(|| denial.get("tool_name"))
                .map_or_else(String::new, |v| {
                    v.as_str().map_or_else(|| v.to_string(), str::to_string)
                });
            shown.chars().take(120).collect()
        })
        .collect();
}

/// MCP and hook config of one run: the brain bridge and the session start hook, nothing else
fn claude_config(brain: &Path, dir: &Path) -> Result<(PathBuf, PathBuf)> {
    let mcp = dir.join("mcp.json");
    let servers =
        json!({"mcpServers": {"brain": {"type": "stdio", "command": brain, "args": ["mcp"]}}});
    fs::write(&mcp, servers.to_string())?;
    let settings = dir.join("settings.json");
    let quoted = format!("'{}'", brain.display().to_string().replace('\'', r"'\''"));
    let hook = json!({"type": "command", "command": format!("{quoted} context --hook")});
    fs::write(
        &settings,
        json!({"hooks": {"SessionStart": [{"hooks": [hook]}]}}).to_string(),
    )?;
    Ok((mcp, settings))
}

/// The issue as the agent would get it from the tracker, fetched at run time so no issue text is kept here
fn prompt(task: &Task, home: &Path) -> Result<String> {
    let Some(issue) = task.issue else {
        return Ok(format!("{}{PROMPT_TAIL}", task.title));
    };

    let out = Command::new("gh")
        .args(["issue", "view", &issue.to_string(), "--json", "title,body"])
        .current_dir(expand(&task.repo, home))
        .output()
        .context("run gh")?;
    if !out.status.success() {
        bail!(
            "gh issue view {issue} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    let found: Value = serde_json::from_slice(&out.stdout).context("parse gh output")?;
    let text = format!(
        "{}\n\n{}",
        found["title"].as_str().unwrap_or(""),
        found["body"].as_str().unwrap_or("")
    );
    Ok(format!("{}{PROMPT_TAIL}", text.trim()))
}

/// Tools of one run: reads and edits stay inside its worktree, and the shell gets fixed forms only
pub fn allowed_tools(tree: &str) -> Vec<String> {
    ["Edit", "Write", "Read", "Grep", "Glob"]
        .iter()
        .map(|tool| format!("{tool}(/{tree}/**)"))
        .chain(["mcp__brain__*".to_string()])
        .chain(SHELL_TOOLS.iter().map(|tool| format!("Bash({tool})")))
        .collect()
}

pub(super) struct Ran {
    pub(super) status: Option<ExitStatus>,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    if let Some(mut pipe) = pipe {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            let _ = tx.send(bytes);
        });
    }
    rx
}

/**
 * Runs `cmd` to its end or `limit`, then kills its process group. A sandboxed program can leave a
 * child that holds the pipes, so the output is waited for only `DRAIN` past the end
 **/
pub(super) fn run_for(mut cmd: Command, limit: Duration) -> Result<Ran> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .with_context(|| format!("run {}", cmd.get_program().to_string_lossy()))?;
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait().context("wait for the child")? {
            break Some(status);
        }

        if Instant::now() >= deadline {
            if let Ok(pid) = libc::pid_t::try_from(child.id()) {
                // SAFETY: kill only sends a signal, to the group this child leads
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }

            let _ = child.kill();
            let _ = child.wait();
            break None;
        }

        thread::sleep(POLL);
    };
    let text = |rx: mpsc::Receiver<Vec<u8>>| {
        String::from_utf8_lossy(&rx.recv_timeout(DRAIN).unwrap_or_default()).to_string()
    };
    Ok(Ran {
        status,
        stdout: text(out),
        stderr: text(err),
    })
}

/// Removes the run's worktree however the run ends
struct Worktree<'a> {
    repo: &'a Path,
    tree: PathBuf,
}

impl Drop for Worktree<'_> {
    fn drop(&mut self) {
        let tree = self.tree.to_string_lossy();
        let _ = git(self.repo, &["worktree", "remove", "--force", &tree]);
    }
}

struct Runner<'a> {
    args: &'a RunArgs,
    backend: sandbox_jail::Backend,
    home: &'a Path,
    work: &'a Path,
}

impl Runner<'_> {
    fn one(&self, task: &Task, prompt: &str, arm: &str, rep: u32) -> Result<Record> {
        let repo = expand(&task.repo, self.home);
        let name = format!("{}-{arm}-{rep}", task.id);
        let tree = self.work.join(&name);
        git(
            &repo,
            &[
                "worktree",
                "add",
                "--detach",
                "--quiet",
                &tree.to_string_lossy(),
                &task.base,
            ],
        )?;
        let _worktree = Worktree {
            repo: &repo,
            tree: tree.clone(),
        };
        let mut record = Record {
            task: task.id.clone(),
            lang: task.lang.clone(),
            arm: arm.to_string(),
            rep,
            model: self.args.model.clone(),
            ..Record::default()
        };
        // The run's own state dir holds its code index and the bridge's spool
        let state = self.work.join(format!("{name}-state"));
        fs::create_dir_all(&state)?;
        let mut env = vec![
            ("BRAIN_CODE_MAP", arm.to_string()),
            ("BRAIN_STATE_DIR", state.display().to_string()),
        ];
        let target = (task.lang == "rust").then(|| {
            let repo_name = repo.file_name().unwrap_or_default().to_string_lossy();
            self.args.state.join(format!("target-{repo_name}"))
        });
        if let Some(target) = &target {
            fs::create_dir_all(target)?;
            env.push(("CARGO_TARGET_DIR", target.display().to_string()));
        }

        let cache = self.args.state.join("cache");
        for (name, dir) in jail::cache_env(&cache) {
            fs::create_dir_all(&dir)?;
            env.push((name, dir.display().to_string()));
        }

        if arm != "off" {
            let mut index = Command::new(&self.args.brain);
            index.args(["code", "index"]).arg(&tree).envs(env.clone());
            if run_for(index, INDEX_TIMEOUT)?.status.is_none() {
                "code index timed out".clone_into(&mut record.check_tail);
                return Ok(record);
            }
        }

        let (mcp, settings) = claude_config(&self.args.brain, &state)?;
        let policy = jail::agent_policy(self.home, &tree, target.as_deref(), &cache);
        let mut agent = jail::command(self.backend, policy, "claude", &AGENT_ENV)?;
        agent
            .args(["-p", prompt, "--model", &self.args.model])
            .args(["--output-format", "stream-json", "--verbose"])
            .arg("--allowedTools")
            .arg(allowed_tools(&tree.to_string_lossy()).join(","))
            .args(["--setting-sources", "project,local", "--settings"])
            .arg(&settings)
            .arg("--mcp-config")
            .arg(&mcp)
            .arg("--strict-mcp-config")
            .current_dir(&tree)
            .envs(env.clone())
            .env_remove("CLAUDECODE");
        if self.args.budget > 0.0 {
            agent.args(["--max-budget-usd", &self.args.budget.to_string()]);
        }

        let started = Instant::now();
        let ran = run_for(agent, self.args.timeout)?;
        record.wall_s = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
        let events: Vec<Value> = ran
            .stdout
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        measure(&events, &mut record);
        // Proof the arm got what it names: the tools in the session's tool list, the map in its context
        record.code_offered = events
            .iter()
            .filter(|e| e.get("type").and_then(Value::as_str) == Some("system"))
            .find_map(|e| {
                e.get("tools")
                    .and_then(Value::as_array)
                    .filter(|t| !t.is_empty())
            })
            .is_some_and(|tools| {
                tools
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|t| code_name(t).is_some())
            });
        record.map_injected = ran.stdout.contains("# Code map");
        record.timed_out = ran.status.is_none();
        // The tests the fix added are laid over the agent's tree, so the check is one it never saw
        for path in &task.overlay {
            let text = git(&repo, &["show", &format!("{}:{path}", task.fix)])?;
            let dest = tree.join(path);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }

            fs::write(&dest, format!("{text}\n"))?;
        }

        let policy = jail::check_policy(self.home, &tree, target.as_deref(), &cache);
        let mut check = jail::command(self.backend, policy, "/bin/sh", &[])?;
        check.args(["-c", &task.check]).current_dir(&tree).envs(env);
        let ran = run_for(check, self.args.check_timeout)?;
        record.success = ran.status.is_some_and(|s| s.success());
        record.check_tail = if ran.status.is_none() {
            "check timed out".to_string()
        } else {
            let all = format!("{}{}", ran.stdout, ran.stderr);
            let skip = all.chars().count().saturating_sub(400);
            all.chars().skip(skip).collect()
        };
        Ok(record)
    }
}

/// The sandbox keeps securityd out of reach, so the agent cannot read its login from the keychain
fn agent_login(var: impl Fn(&str) -> Option<OsString>) -> Result<()> {
    if ["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_API_KEY"]
        .iter()
        .any(|name| var(name).is_some_and(|value| !value.is_empty()))
    {
        return Ok(());
    }

    bail!(
        "the code map eval agent cannot reach the keychain in its sandbox, so set \
         CLAUDE_CODE_OAUTH_TOKEN (from `claude setup-token`) or ANTHROPIC_API_KEY"
    )
}

/// Runs the tasks in every arm, each agent and check in the sandbox, and prints the results table
pub fn run(args: &RunArgs, out: &mut impl Write) -> Result<()> {
    let backend = jail::backend("the code map eval")?;
    let home = jail::home()?;
    agent_login(|name| env::var_os(name))?;
    for arm in &args.arms {
        if !ARMS.contains(&arm.as_str()) {
            bail!("unknown arm {arm}, expected one of {}", ARMS.join(", "));
        }
    }

    let mut tasks = read_tasks(&args.file)?;
    if !args.tasks.is_empty() {
        tasks.retain(|task| args.tasks.contains(&task.id));
    }

    let prompts = tasks
        .iter()
        .map(|task| prompt(task, &home))
        .collect::<Result<Vec<_>>>()?;
    let results = args.file.with_file_name("results");
    fs::create_dir_all(&results)?;
    let path = if let Some(path) = &args.out {
        path.clone()
    } else {
        let stamp = Command::new("date")
            .arg("+%Y%m%d-%H%M%S")
            .output()
            .context("run date")?;
        let stamp = String::from_utf8_lossy(&stamp.stdout).trim().to_string();
        results.join(format!("{stamp}.jsonl"))
    };
    let done: HashSet<(String, String, u32)> = read_records(&path)?
        .into_iter()
        .map(|r| (r.task, r.arm, r.rep))
        .collect();
    // Resolved, since a permission rule names /private/var and not the /var link macOS hands out
    let scratch = tempfile::Builder::new().prefix("codemap-eval-").tempdir()?;
    let work = scratch.path().canonicalize()?;
    let runner = Runner {
        args,
        backend,
        home: &home,
        work: &work,
    };
    // Arms alternate inside each rep, so a model or cache change over the night hits them alike
    for rep in 0..args.reps {
        for (task, prompt) in tasks.iter().zip(&prompts) {
            for arm in &args.arms {
                if done.contains(&(task.id.clone(), arm.clone(), rep)) {
                    continue;
                }

                let record = runner.one(task, prompt, arm, rep)?;
                let mut file = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)?;
                writeln!(file, "{}", serde_json::to_string(&record)?)?;
                writeln!(
                    out,
                    "{} {arm} rep {rep}: {} {} calls {} in {} s",
                    task.id,
                    if record.success { "ok" } else { "FAIL" },
                    record.tool_calls,
                    record.input_tokens,
                    record.wall_s
                )?;
            }
        }
    }
    write!(out, "{}", table(&path)?)?;
    Ok(())
}

fn read_records(path: &Path) -> Result<Vec<Record>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(vec![]),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).with_context(|| format!("parse {}", path.display())))
        .collect()
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "run counts and token sums are far below 2^52, so they convert to f64 exactly"
)]
fn float(n: u64) -> f64 {
    n as f64
}

fn mean(rows: &[&Record], key: impl Fn(&Record) -> f64) -> f64 {
    if rows.is_empty() {
        return 0.0;
    }

    let len = u64::try_from(rows.len()).unwrap_or(u64::MAX);
    rows.iter().map(|row| key(row)).sum::<f64>() / float(len)
}

fn successes(rows: &[&Record]) -> usize {
    rows.iter().filter(|row| row.success).count()
}

/// A whole number with thousands separators, as Python's `{:,.0f}`
fn thousands(value: f64) -> String {
    let digits = format!("{:.0}", value.abs());
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }

        out.push(c);
    }
    if value.round() < 0.0 {
        out.insert(0, '-');
    }

    out
}

fn percent(change: f64) -> String {
    format!("{:+.0}%", change * 100.0)
}

/// The results table of a run file, written beside it as markdown
pub fn table(path: &Path) -> Result<String> {
    let rows = read_records(path)?;
    let arms: Vec<&str> = ARMS
        .into_iter()
        .filter(|arm| rows.iter().any(|row| row.arm == *arm))
        .collect();
    let tasks: BTreeSet<&str> = rows.iter().map(|row| row.task.as_str()).collect();
    let models: BTreeSet<&str> = rows.iter().map(|row| row.model.as_str()).collect();
    let of = |arm: &str| -> Vec<&Record> { rows.iter().filter(|row| row.arm == arm).collect() };
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let mut lines = vec![
        format!("# Code map eval {stem}"),
        String::new(),
        format!(
            "{} tasks, {} runs, model {}.",
            tasks.len(),
            rows.len(),
            models.into_iter().collect::<Vec<_>>().join(", ")
        ),
        String::new(),
        "| arm | runs | success | tool calls | input tokens | output tokens | wall s | code calls | map/where after start map | ignored |".to_string(),
        "|---|---|---|---|---|---|---|---|---|---|".to_string(),
    ];
    let base = of("off");
    for arm in &arms {
        let sub = of(arm);
        let after: u64 = sub
            .iter()
            .flat_map(|row| {
                ["code_map", "code_where"].map(|t| row.code_by_tool.get(t).copied().unwrap_or(0))
            })
            .sum();
        lines.push(format!(
            "| {arm} | {} | {}/{} | {:.1} | {} | {} | {:.0} | {} | {} | {} |",
            sub.len(),
            successes(&sub),
            sub.len(),
            mean(&sub, |r| float(r.tool_calls)),
            thousands(mean(&sub, |r| float(r.input_tokens))),
            thousands(mean(&sub, |r| float(r.output_tokens))),
            mean(&sub, |r| r.wall_s),
            sub.iter().map(|r| r.code_calls).sum::<u64>(),
            if *arm == "on" {
                after.to_string()
            } else {
                "-".to_string()
            },
            sub.iter().map(|r| r.code_ignored).sum::<u64>(),
        ));
    }
    if !base.is_empty() {
        lines.extend([
            String::new(),
            "| arm | tool calls vs off | input tokens vs off | success vs off | ship rule |"
                .to_string(),
            "|---|---|---|---|---|".to_string(),
        ]);
        let ok = |r: &Record| if r.success { 1.0 } else { 0.0 };
        for arm in arms.iter().filter(|arm| **arm != "off") {
            let sub = of(arm);
            let calls = mean(&sub, |r| float(r.tool_calls))
                / mean(&base, |r| float(r.tool_calls)).max(1e-9)
                - 1.0;
            let tokens = mean(&sub, |r| float(r.input_tokens))
                / mean(&base, |r| float(r.input_tokens)).max(1e-9)
                - 1.0;
            let success = mean(&sub, ok) - mean(&base, ok);
            let ship = (calls <= -0.2 || tokens <= -0.2) && success >= 0.0;
            lines.push(format!(
                "| {arm} | {} | {} | {} | {} |",
                percent(calls),
                percent(tokens),
                percent(success),
                if ship { "pass" } else { "fail" }
            ));
        }
    }
    let heads: Vec<String> = arms
        .iter()
        .map(|a| format!("{a} ok | {a} calls | {a} tokens"))
        .collect();
    lines.push(String::new());
    lines.push(format!("| task | {} |", heads.join(" | ")));
    lines.push(format!("|---|{}", "---|".repeat(3 * arms.len())));
    for task in &tasks {
        let mut cells = Vec::new();
        for arm in &arms {
            let sub: Vec<&Record> = rows
                .iter()
                .filter(|row| row.task == *task && row.arm == *arm)
                .collect();
            cells.push(format!("{}/{}", successes(&sub), sub.len()));
            cells.push(format!("{:.0}", mean(&sub, |r| float(r.tool_calls))));
            cells.push(thousands(mean(&sub, |r| float(r.input_tokens))));
        }
        lines.push(format!("| {task} | {} |", cells.join(" | ")));
    }
    let text = format!("{}\n", lines.join("\n"));
    fs::write(path.with_extension("md"), &text)?;
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ml::jail;
    use crate::testing::NO_WAIT;

    const TREE: &str = "/work/task-on-1";

    #[test]
    fn read_stays_in_the_worktree_and_no_shell_prefix_can_run_code() {
        let tools = allowed_tools(TREE);
        for scoped in ["Read", "Grep", "Glob", "Edit", "Write"] {
            assert!(
                tools.contains(&format!("{scoped}(/{TREE}/**)")),
                "{tools:?}"
            );
            assert!(!tools.iter().any(|t| t == scoped), "{tools:?}");
        }

        let exec = [
            "npx", "bunx", "npm", "sed", "bun", "node", "python", "sh", "bash", "env", "xargs",
            "find", "awk", "rg", "cat", "head", "tail", "ls",
        ];
        let bash: Vec<&str> = tools
            .iter()
            .filter_map(|t| t.strip_prefix("Bash("))
            .collect();
        assert!(bash.len() > 1, "{tools:?}");
        for tool in bash {
            let command = tool.trim_end_matches(')');
            let first = command.split(' ').next().unwrap();
            // `bun test` runs the repo's tests, a bare `bun *` would run any script
            assert!(
                !exec.contains(&first) || command.starts_with("bun test "),
                "{command}"
            );
            assert!(
                !command.contains("--pre") && !command.contains("--output"),
                "{command}"
            );
            // git takes fixed forms, a wildcard would pass `--output=<path>`
            if first == "git" {
                assert!(
                    ["git status", "git log --oneline"].contains(&command),
                    "{command}"
                );
            }
        }
    }

    /**
     * The agent may run any code its tests or build files hold, so the sandbox it runs in is what
     * keeps a credential and launchctl out of reach. Seatbelt cannot nest, so inside another sandbox the test
     * checks the refusal instead
     **/
    #[test]
    fn an_eval_agent_command_cannot_read_a_hidden_credential() {
        let backend = match sandbox_jail::Backend::detect() {
            Ok(backend) => backend,
            Err(err) => {
                let refused = jail::refuse("the code map eval", Err(err)).unwrap_err();
                assert!(
                    refused.to_string().contains("runs only in a sandbox"),
                    "{refused}"
                );
                eprintln!("no sandbox starts here, checked the refusal: {refused}");
                return;
            }
        };
        let home = tempfile::tempdir().unwrap();
        let key = home.path().join(".ssh/id_ed25519");
        fs::create_dir_all(key.parent().unwrap()).unwrap();
        fs::write(&key, "secret key").unwrap();
        let tree = home.path().join("tree");
        fs::create_dir_all(&tree).unwrap();
        fs::write(tree.join("lib.rs"), "fn main() {}").unwrap();
        let cache = home.path().join("eval-state/cache");
        for (_, dir) in jail::cache_env(&cache) {
            fs::create_dir_all(dir).unwrap();
        }
        let run = |program: &str, arg: &Path| {
            let policy = jail::agent_policy(home.path(), &tree, None, &cache);
            let mut cmd = jail::command(backend, policy, program, &AGENT_ENV).unwrap();
            cmd.arg(arg).current_dir(&tree);
            run_for(cmd, Duration::from_secs(30)).unwrap()
        };

        let ran = run("/bin/cat", &key);
        assert!(
            !ran.status.unwrap().success(),
            "read the key: {}",
            ran.stdout
        );
        assert!(!ran.stdout.contains("secret key"), "{}", ran.stdout);
        // The same command reads the worktree, so the failure above is the rule and not a broken sandbox
        let ran = run("/bin/cat", &tree.join("lib.rs"));
        assert!(ran.status.unwrap().success(), "{}", ran.stderr);
        assert_eq!(ran.stdout, "fn main() {}", "the worktree reads");
        // launchctl starts a job outside Seatbelt, so it must not run at all
        if backend == sandbox_jail::Backend::Seatbelt {
            let ran = run("/bin/launchctl", Path::new("list"));
            assert!(
                !ran.status.unwrap().success(),
                "launchctl ran: {}",
                ran.stdout
            );
        }
    }

    #[test]
    fn an_agent_without_a_token_login_refuses() {
        let err = agent_login(|_| None).unwrap_err().to_string();
        assert!(err.contains("claude setup-token"), "{err}");
        assert!(agent_login(|name| (name == "ANTHROPIC_API_KEY").then(|| "".into())).is_err());
        assert!(
            agent_login(|name| (name == "CLAUDE_CODE_OAUTH_TOKEN").then(|| "t".into())).is_ok()
        );
    }

    #[test]
    fn a_command_past_its_limit_is_killed_with_its_children() {
        let mut sh = Command::new("/bin/sh");
        sh.args(["-c", "sleep 30 & echo started; wait"]);
        let started = Instant::now();
        let ran = run_for(sh, Duration::from_millis(500)).unwrap();
        assert!(ran.status.is_none(), "the command ended on its own");
        assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
        assert_eq!(
            ran.stdout, "started\n",
            "the output before the kill is kept"
        );
    }

    #[test]
    fn fnmatch_star_crosses_slashes() {
        assert!(
            glob_match("tests/*.rs", "tests/cli_write.rs"),
            "a test file"
        );
        assert!(
            glob_match("*.test.ts", "src/a/b.test.ts"),
            "star crosses a slash"
        );
        assert!(!glob_match("tests/*.rs", "src/lib.rs"), "another dir");
        assert!(glob_match("a?c", "abc"), "one character");
    }

    #[test]
    fn measure_counts_tokens_and_a_code_call_a_grep_ignored() {
        let events = [
            json!({"type": "system", "tools": ["mcp__brain__code_where", "Read"]}),
            json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "name": "mcp__brain__code_where", "input": {"name": "spool_write"}},
                {"type": "tool_use", "name": "Grep", "input": {"pattern": "fn spool_write"}},
                {"type": "tool_use", "name": "mcp__brain__code_map", "input": {}},
            ]}}),
            json!({"type": "result", "subtype": "success", "num_turns": 4, "total_cost_usd": 0.5,
                "usage": {"input_tokens": 10, "cache_read_input_tokens": 90, "output_tokens": 7},
                "permission_denials": [{"tool_name": "Bash", "tool_input": {"command": "curl x"}}]}),
        ];
        let mut record = Record::default();
        measure(&events, &mut record);
        assert_eq!(record.tool_calls, 3, "every tool call");
        assert_eq!(record.code_calls, 2, "the brain code calls");
        assert_eq!(record.code_ignored, 1, "the grep for the same name");
        assert_eq!(record.input_tokens, 100, "cache reads count");
        assert_eq!(record.output_tokens, 7, "output tokens");
        assert!(record.agent_ok, "a success result");
        assert_eq!(record.denied, ["curl x"], "the denied command");
    }

    #[test]
    fn the_table_compares_each_arm_with_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.jsonl");
        let row = |arm: &str, calls: u64, tokens: u64| Record {
            task: "brain-abc".into(),
            arm: arm.into(),
            model: "sonnet".into(),
            tool_calls: calls,
            input_tokens: tokens,
            success: true,
            ..Record::default()
        };
        let text = [row("off", 10, 20_000), row("on", 5, 30_000)]
            .iter()
            .map(|r| serde_json::to_string(r).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, text).unwrap();
        let table = table(&path).unwrap();
        assert!(
            table.contains("| off | 1 | 1/1 | 10.0 | 20,000 |"),
            "{table}"
        );
        assert!(
            table.contains("| on | -50% | +50% | +0% | pass |"),
            "{table}"
        );
        assert!(
            dir.path().join("run.md").exists(),
            "the table is written beside the run"
        );
    }
}
