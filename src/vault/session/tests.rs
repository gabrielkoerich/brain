use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::Result;

use crate::config::Config;
use crate::store::db::Writer;
use crate::store::sqlite::open_reader;
use crate::vault::import::Roots;
use crate::vault::session::spool::Spool;
use crate::vault::session::{
    Local, Options, Push, PushResult, Seen, ServerStatus, Sink, Stats, collect_into, collect_with,
    repo_for_path, with_home,
};
use crate::{config, text::redact};

pub(super) struct Tree {
    _dir: tempfile::TempDir,
    pub(super) config: Config,
    pub(super) opts: Options,
    pub(super) secret: String,
}

impl Tree {
    pub(super) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let vault = dir.path().join("vault");
        let data = dir.path().join("data");
        let claude = home.join(".claude/projects/-home-alice-Projects-webapp");
        let codex = home.join(".codex/sessions/2026/10/28");
        fs::create_dir_all(home.join("Projects/webapp")).unwrap();
        fs::create_dir_all(&claude).unwrap();
        fs::create_dir_all(&codex).unwrap();
        fs::create_dir_all(&vault).unwrap();
        fs::create_dir_all(&data).unwrap();

        let secret = redact::github_token();
        let claude_jsonl = with_home(
            include_str!("../../../tests/fixtures/sessions/claude.jsonl"),
            &home,
        )
        .replace("{{SECRET}}", &secret);
        fs::write(claude.join("a1b2c3d4-0000-4000.jsonl"), &claude_jsonl).unwrap();
        fs::write(
            codex.join("rollout-2026-10-28T11-40-00-01900000-0000-7000-8000-000000000002.jsonl"),
            with_home(
                include_str!("../../../tests/fixtures/sessions/codex.jsonl"),
                &home,
            ),
        )
        .unwrap();

        // A tmp checkout holds scratch work, so its sessions are never archived
        let scratch = home.join(".claude/projects/-private-tmp-claude-501-scratch");
        fs::create_dir_all(&scratch).unwrap();
        fs::write(scratch.join("c0ffee00-dead-beef.jsonl"), &claude_jsonl).unwrap();

        let opencode = dir.path().join("opencode.db");
        let conn = rusqlite::Connection::open(&opencode).unwrap();
        conn.execute_batch(&with_home(super::opencode::FIXTURE_SQL, &home))
            .unwrap();
        drop(conn);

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

        let opts = Options {
            claude: Some(home.join(".claude/projects")),
            codex: Some(home.join(".codex/sessions")),
            opencode: Some(opencode),
            grok: None,
            home,
            limit: None,
        };
        Self {
            _dir: dir,
            config,
            opts,
            secret,
        }
    }

    pub(super) fn run(&self) -> Stats {
        let writer = Writer::open(&self.config).unwrap();
        collect_with(&self.config, &self.opts, &writer).unwrap()
    }

    pub(super) fn raw(&self, rel: &str) -> String {
        fs::read_to_string(self.config.raw_dir().join(rel)).unwrap()
    }
}

pub(super) struct Refusing;

impl Sink for Refusing {
    fn checkpoint(&self, _: &str, _: &str) -> Result<Option<Seen>> {
        Ok(None)
    }

    fn push(&self, _: Push) -> Result<PushResult> {
        anyhow::bail!("413 Payload Too Large")
    }
}

/// A server that can be down, and that answers 400 for one session and 403 for another
#[derive(Default)]
pub(super) struct Scripted {
    pub(super) down: AtomicBool,
    pub(super) refuse: Option<&'static str>,
    pub(super) forbid: Option<&'static str>,
    pub(super) pushed: Mutex<Vec<String>>,
}

impl Sink for Scripted {
    fn checkpoint(&self, _: &str, _: &str) -> Result<Option<Seen>> {
        Ok(None)
    }

    fn push(&self, req: Push) -> Result<PushResult> {
        if self.down.load(Ordering::SeqCst) {
            anyhow::bail!("502 Bad Gateway");
        }
        if self.refuse == Some(req.id.as_str()) {
            return Err(ServerStatus {
                code: 400,
                body: "bad request".into(),
            }
            .into());
        }
        if self.forbid == Some(req.id.as_str()) {
            return Err(ServerStatus {
                code: 403,
                body: r#"{"error":"forbidden"}"#.into(),
            }
            .into());
        }
        self.pushed
            .lock()
            .unwrap()
            .push(format!("{}/{}", req.agent, req.id));
        Ok(PushResult {
            written: !req.ignore,
            ignored: req.ignore,
        })
    }
}

impl Scripted {
    pub(super) fn ids(&self) -> Vec<String> {
        self.pushed.lock().unwrap().clone()
    }
}

/// The same steps as `push_with`, with no HTTP
pub(super) fn run_spooled(tree: &Tree, sink: &Scripted, spool: &Spool) -> Stats {
    let mut flushed = Stats::default();
    spool.flush(sink, &mut flushed);
    let mut stats = collect_into(&tree.opts, sink, Some(spool)).unwrap();
    stats.flushed += flushed.flushed;
    stats.rejected += flushed.rejected;
    stats
}

pub(super) const CLAUDE_ID: &str = "a1b2c3d4-0000-4000";

pub(super) fn log_of(root: &Path) -> String {
    fs::read_to_string(root.join("collect.log")).unwrap_or_default()
}

/// Every push the collector makes, handed on to the local server code
pub(super) struct Recording<'a> {
    pub(super) local: Local<'a>,
    pub(super) pushes: Mutex<Vec<Push>>,
}

impl Sink for Recording<'_> {
    fn checkpoint(&self, agent: &str, id: &str) -> Result<Option<Seen>> {
        self.local.checkpoint(agent, id)
    }

    fn push(&self, req: Push) -> Result<PushResult> {
        self.pushes.lock().unwrap().push(req.clone());
        self.local.push(req)
    }
}

impl Recording<'_> {
    /// The pushes of session `id` since the last call
    pub(super) fn take(&self, id: &str) -> Vec<Push> {
        let mut pushes = self.pushes.lock().unwrap();
        let (mine, rest) = pushes.drain(..).partition(|push| push.id == id);
        *pushes = rest;
        mine
    }
}

pub(super) fn claude_line(home: &Path, kind: &str, content: &serde_json::Value) -> String {
    let record = serde_json::json!({
        "type": kind,
        "cwd": format!("{}/Projects/webapp", home.display()),
        "timestamp": "2026-10-28T10:00:00Z",
        "message": { "role": kind, "content": content },
    });
    format!("{record}\n")
}

pub(super) fn turn(home: &Path, question: &str, answer: &str) -> String {
    let mut text = claude_line(home, "user", &serde_json::json!(question));
    text.push_str(&claude_line(
        home,
        "assistant",
        &serde_json::json!([{ "type": "text", "text": answer }]),
    ));
    text
}

/// A session of `calls` tool calls whose outputs weigh `output` bytes each
pub(super) fn big_session(home: &Path, calls: usize, output: usize) -> String {
    let mut text = turn(home, "why is the big session slow", "reading the logs");
    for at in 0..calls {
        let id = format!("toolu_{at}");
        text += &claude_line(
            home,
            "assistant",
            &serde_json::json!([{ "type": "tool_use", "id": id, "name": "Bash",
                "input": { "command": format!("cat log-{at}") } }]),
        );
        text += &claude_line(
            home,
            "user",
            &serde_json::json!([{ "type": "tool_result", "tool_use_id": id,
                "content": format!("log {at} {}", "x".repeat(output)) }]),
        );
    }
    text
}

pub(super) fn doc_chunks(config: &Config, path: &str) -> Vec<(i64, i64, Option<String>, String)> {
    let conn = open_reader(&config.index_db()).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT c.id, c.ordinal, c.heading, c.text FROM chunks c JOIN docs d ON d.id = c.doc_id
             WHERE d.path = ?1 ORDER BY c.ordinal",
        )
        .unwrap();
    stmt.query_map([path], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

pub(super) fn touch(file: &Path, secs: u64) {
    let at = SystemTime::now() + Duration::from_secs(secs);
    fs::File::options()
        .append(true)
        .open(file)
        .unwrap()
        .set_modified(at)
        .unwrap();
}

#[test]
fn maps_worktrees_and_projects_to_one_repo() {
    let roots = Roots::defaults(Path::new("/home/alice"));
    let repos = vec!["webapp".to_string(), "shop".to_string()];
    for path in [
        "/home/alice/Projects/webapp",
        "/home/alice/Projects/webapp/md/pds",
        "/home/alice/.worktrees/webapp/gh-issue-1",
        "/home/alice/.worktrees/webapp/feat-x",
        "/home/alice/.grok/worktrees/webapp/subagent-1a2b",
        "/home/alice/Projects/webapp/.claude/worktrees/justfile",
    ] {
        assert_eq!(
            repo_for_path(Path::new(path), &roots, &repos).as_deref(),
            Some("webapp"),
            "{path}"
        );
    }
    assert_eq!(
        repo_for_path(Path::new("/srv/checkouts/shop/src"), &roots, &repos).as_deref(),
        Some("shop")
    );
    // Roots from the environment replace the defaults, and `~/` names the home
    let custom = Roots::parse(
        Path::new("/home/alice"),
        Some(OsStr::new("~/code/trees:/srv/trees")),
        Some(OsStr::new("~/src")),
    );
    for (path, repo) in [
        ("/home/alice/code/trees/shop/feat-x", Some("shop")),
        ("/srv/trees/webapp/feat-y", Some("webapp")),
        ("/home/alice/src/shop", Some("shop")),
        ("/home/alice/.worktrees/other/feat-z", None),
    ] {
        assert_eq!(
            repo_for_path(Path::new(path), &custom, &[]).as_deref(),
            repo,
            "{path}"
        );
    }
}

#[test]
fn refuses_tmp_jobs_the_root_and_a_branch_name_under_a_worktree_root() {
    let roots = Roots::defaults(Path::new("/home/alice"));
    let repos = vec!["webapp".to_string()];
    for path in [
        "/",
        "/tmp/scratch",
        "/private/tmp/claude-501/webapp",
        "/var/folders/83/abc/T/tmp",
        "/home/alice/.claude/jobs/abc/webapp",
        "/home/alice/.worktrees/task-20-flat-layout-with-no-repo-level",
        "/home/alice/.worktrees/gh-task-122-nested-worktree/gh-task-123-inner",
    ] {
        assert_eq!(
            repo_for_path(Path::new(path), &roots, &repos),
            None,
            "{path}"
        );
    }
}
