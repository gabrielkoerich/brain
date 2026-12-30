use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc;
use std::thread;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use brain::config::{Config, Net};
use brain::read::code::TOOLS;
use brain::serve::http::Server;
use brain::store::db::Writer;
use brain::testing::{BLOCKED, NO_WAIT};
use brain::vault::session::{BRAIN_HEADER, Spool, SpooledWrite, Unreachable, send};
use brain::{
    config,
    serve::{http, token},
    upkeep::ingest,
};
use serde_json::{Value, json};

const REPLY_TIMEOUT: Duration = Duration::from_secs(20);

struct Tree {
    _dir: tempfile::TempDir,
    root: PathBuf,
    base: String,
    token: String,
    config: Config,
    acl: PathBuf,
    server: Option<Server>,
}

impl Tree {
    /// Stops the server the way a deploy does, and the port refuses connections until `start`
    fn stop(&mut self) {
        self.server.take();
    }

    fn start(&mut self) {
        let writer = Writer::open(&self.config).unwrap();
        let addr = self.base.trim_start_matches("http://").parse().unwrap();
        let server = http::spawn(self.config.clone(), writer, &self.acl, addr).unwrap();
        self.server = Some(server);
    }
}

/// Accepts connections on the server's address and never answers, as a server that hangs does
struct BlackHole {
    _stop: mpsc::Sender<()>,
    done: Option<JoinHandle<()>>,
}

impl BlackHole {
    fn start(base: &str) -> Self {
        let listener = TcpListener::bind(base.trim_start_matches("http://")).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (stop, stopped) = mpsc::channel::<()>();
        // The sender drops with the black hole, also on a panic, and a disconnected channel stops the loop
        let done = thread::spawn(move || {
            let mut held = Vec::new();
            while let Err(mpsc::TryRecvError::Empty) = stopped.try_recv() {
                match listener.accept() {
                    Ok((stream, _)) => held.push(stream),
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Self {
            _stop: stop,
            done: Some(done),
        }
    }

    /// Frees the port, so the server can bind it again
    fn close(mut self) {
        let done = self.done.take().unwrap();
        drop(self);
        done.join().unwrap();
    }
}

fn tree() -> Tree {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let vault = root.join("vault");
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    // One note per project on the same word. Equal scores keep the walk order, so alpha leads
    write(
        &vault.join("projects/alpha/note.md"),
        "---\ntitle: Alpha deploys\nscope: project\nproject: alpha\n---\n\nboostword lives here. Alpha padding unique to alpha.\n",
    );
    write(
        &vault.join("projects/project-a/note.md"),
        "---\ntitle: Project A deploys\nscope: project\nproject: project-a\n---\n\nboostword lives here. Zebra padding unique to project-a.\n",
    );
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
    ingest::run(&config).unwrap();
    let token = token::add(&config, "agent").unwrap();
    let acl = root.join("acl.toml");
    fs::write(
        &acl,
        "[client.agent]\ngrants = [{ scope = \"*\", perm = \"admin\" }]\n",
    )
    .unwrap();
    let writer = Writer::open(&config).unwrap();
    let server = http::spawn(config.clone(), writer, &acl, "127.0.0.1:0".parse().unwrap()).unwrap();
    let base = server.base();
    Tree {
        _dir: dir,
        root,
        base,
        token,
        config,
        acl,
        server: Some(server),
    }
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "brain")
        .env("GIT_AUTHOR_EMAIL", "brain@localhost")
        .env("GIT_COMMITTER_NAME", "brain")
        .env("GIT_COMMITTER_EMAIL", "brain@localhost")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A repo named after a remote the vault does not know, so only the remote can name the project
fn worktree_of_project_a(root: &Path) -> PathBuf {
    let repo = root.join("checkouts/project-a-main");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "git@github.com:alice/project-a.git",
        ],
    );
    fs::write(repo.join("README.md"), "project-a\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "first"]);
    let worktree = root.join("worktrees/project-a/gh-issue-23");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "gh-issue-23",
            worktree.to_str().unwrap(),
        ],
    );
    worktree
}

struct Agent {
    child: Child,
    lines: mpsc::Receiver<String>,
}

impl Agent {
    /// Starts the bridge with a config path that does not exist, since it must not need one
    fn start(base: &str, token: &str, cwd: &Path) -> Self {
        Self::start_with(base, token, cwd, &cwd.join(".brain-state"))
    }

    fn start_with(base: &str, token: &str, cwd: &Path, state: &Path) -> Self {
        Self::start_exe(
            base,
            token,
            cwd,
            state,
            Path::new(env!("CARGO_BIN_EXE_brain")),
        )
    }

    /// `exe` is the binary the bridge starts for background work
    fn start_exe(base: &str, token: &str, cwd: &Path, state: &Path, exe: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_brain"))
            .arg("--config")
            .arg(cwd.join("no-such-brain.toml"))
            .arg("mcp")
            .current_dir(cwd)
            .env("BRAIN_URL", base)
            .env("BRAIN_TOKEN", token)
            .env_remove("BRAIN_PROJECT")
            .env("BRAIN_STATE_DIR", state)
            // An empty token must never be filled in from the login of the machine that runs the test
            .env("XDG_CONFIG_HOME", state.join("no-login"))
            .env("BRAIN_EXE", exe)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    return;
                }
            }
        });
        Self { child, lines }
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{}", serde_json::to_string(message).unwrap()).unwrap();
        stdin.flush().unwrap();
    }

    fn reply(&mut self) -> Value {
        let line = self.line();
        serde_json::from_str(&line).unwrap_or_else(|err| panic!("{err}: {line}"))
    }

    fn line(&mut self) -> String {
        self.lines
            .recv_timeout(REPLY_TIMEOUT)
            .expect("the bridge sent no reply")
    }

    fn initialize(&mut self) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1.0" }
            }
        }));
        let reply = self.reply();
        assert!(
            reply["result"]["capabilities"]["tools"].is_object(),
            "{reply}"
        );
        self.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    }

    fn call(&mut self, id: i64, tool: &str, args: &Value) -> Value {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": tool, "arguments": args }
        }));
        let reply = self.reply();
        assert_eq!(reply["id"], json!(id), "{reply}");
        reply
    }

    /// The text of a tool call that must succeed
    fn ok(&mut self, id: i64, tool: &str, args: &Value) -> String {
        let reply = self.call(id, tool, args);
        assert_eq!(reply["result"]["isError"], json!(false), "{reply}");
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    fn list(&mut self, id: i64) -> Value {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": "tools/list" }));
        let reply = self.reply();
        assert_eq!(reply["id"], json!(id), "{reply}");
        reply
    }

    fn search(&mut self, id: i64, args: &Value) -> Vec<Value> {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "search", "arguments": args }
        }));
        let reply = self.reply();
        assert_eq!(reply["id"], json!(id), "{reply}");
        let result = &reply["result"];
        assert!(!result["isError"].as_bool().unwrap_or(false), "{reply}");
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        serde_json::from_str(text).unwrap_or_else(|err| panic!("{err}: {text}"))
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn paths(hits: &[Value]) -> Vec<String> {
    hits.iter()
        .map(|hit| hit["path"].as_str().unwrap_or_default().to_string())
        .collect()
}

#[test]
fn a_worktree_of_project_a_boosts_project_a_with_no_project_argument() {
    let tree = tree();
    let worktree = worktree_of_project_a(&tree.root);

    let mut agent = Agent::start(&tree.base, &tree.token, &worktree);
    agent.initialize();
    let hits = agent.search(2, &json!({ "query": "boostword" }));
    let found = paths(&hits);
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(found[0], "vault/projects/project-a/note.md", "{found:?}");

    // The same search from outside a repo gets no project, so the other note comes back first
    let outside = tree.root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let mut plain = Agent::start(&tree.base, &tree.token, &outside);
    plain.initialize();
    let found = paths(&plain.search(2, &json!({ "query": "boostword" })));
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(found[0], "vault/projects/alpha/note.md", "{found:?}");

    // An explicit project still wins over the detected one
    let found = paths(&agent.search(3, &json!({ "query": "boostword", "project": "alpha" })));
    assert_eq!(found, vec!["vault/projects/alpha/note.md".to_string()]);
}

#[test]
fn a_login_with_no_token_reads_and_writes_through_the_bridge_on_a_trusted_network() {
    let mut tree = tree();
    let cwd = tree.root.join("outside");
    fs::create_dir_all(&cwd).unwrap();

    tree.stop();
    fs::remove_file(&tree.acl).unwrap();
    tree.config.server.trusted_networks = vec![Net::try_from("127.0.0.0/8".to_string()).unwrap()];
    tree.start();

    let mut agent = Agent::start(&tree.base, "", &cwd);
    agent.initialize();
    let found = paths(&agent.search(2, &json!({ "query": "boostword" })));
    assert_eq!(found.len(), 2, "{found:?}");
    let text = agent.ok(
        3,
        "remember",
        &json!({ "name": "no-token-note", "body": "notokenword lives here." }),
    );
    assert_queued(&text);
    eventually("the write of a login with no token lands", || {
        !notes_with(&tree.root, "notokenword").is_empty()
    });
    // The note names the caller by its network address, since no token names a client
    let note = fs::read_to_string(&notes_with(&tree.root, "notokenword")[0]).unwrap();
    assert!(note.contains("net:127.0.0.1"), "{note}");
}

#[test]
fn a_server_that_is_down_gets_an_error_and_not_a_hang() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);

    let mut agent = Agent::start(&dead, "no-token", dir.path());
    agent.send(&json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/list" }));
    let reply = agent.reply();
    assert_eq!(reply["id"], json!(7), "{reply}");
    assert_eq!(reply["error"]["code"], json!(-32603), "{reply}");
    let message = reply["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("unreachable"), "{reply}");

    // The bridge stays up for the next call and ends on EOF
    agent.send(&json!({ "jsonrpc": "2.0", "id": 8, "method": "tools/list" }));
    assert_eq!(agent.reply()["id"], json!(8));
    drop(agent.child.stdin.take());
    let deadline = Instant::now() + REPLY_TIMEOUT;
    loop {
        if let Some(status) = agent.child.try_wait().unwrap() {
            assert!(status.success(), "{status}");
            break;
        }
        assert!(Instant::now() < deadline, "the bridge did not exit");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_bridge_needs_a_url() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_brain"))
        .arg("mcp")
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .env_remove("BRAIN_URL")
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .env("BRAIN_TOKEN", "t")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("BRAIN_URL"), "{stderr}");
}

const PASS: u8 = 0;
const DOWN: u8 = 1;
/// The server applies the request and the client still gets a 502, as when the proxy times out
const APPLY_THEN_502: u8 = 2;
/// The server holds the request for `SLOW_DELAY`, or until the mode changes
const SLOW: u8 = 3;
/// Holds only a call to a write tool for `SLOW_DELAY`, so a read through the same proxy answers
const SLOW_WRITES: u8 = 4;
/// Stops listening, so a connect is refused as when brain is not running
const REFUSE: u8 = 5;
/// A call to a write tool gets a 500 that never goes away, a read passes
const FAIL_WRITES: u8 = 6;
/// Relays to the server and drops its `x-brain` header, as a server from before the header does
const NO_HEADER: u8 = 7;
const SLOW_DELAY: Duration = BLOCKED;

/// A reverse proxy in front of the test server, like the one that answered 502 in production
struct Proxy {
    base: String,
    mode: Arc<AtomicU8>,
    _stop: mpsc::Sender<()>,
}

impl Proxy {
    fn start(upstream: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let mode = Arc::new(AtomicU8::new(PASS));
        let (stop, stopped) = mpsc::channel::<()>();
        let upstream: Arc<str> = Arc::from(upstream);
        let shared = Arc::clone(&mode);
        // The sender drops with the proxy, also on a panic, and a disconnected channel stops the loop
        thread::spawn(move || {
            let mut listener = Some(listener);
            while let Err(mpsc::TryRecvError::Empty) = stopped.try_recv() {
                if shared.load(Ordering::SeqCst) == REFUSE {
                    listener = None;
                } else if listener.is_none() {
                    listener = TcpListener::bind(addr).ok();
                    if let Some(open) = &listener {
                        open.set_nonblocking(true).unwrap();
                    }
                }
                match listener.as_ref().map(TcpListener::accept) {
                    Some(Ok((stream, _))) => {
                        // One thread per connection, so a read never queues behind a held write
                        let (upstream, shared) = (Arc::clone(&upstream), Arc::clone(&shared));
                        thread::spawn(move || {
                            let _ = relay(stream, &upstream, &shared);
                        });
                    }
                    _ => thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Self {
            base,
            mode,
            _stop: stop,
        }
    }

    fn set(&self, mode: u8) {
        self.mode.store(mode, Ordering::SeqCst);
    }
}

fn relay(stream: TcpStream, upstream: &str, shared: &AtomicU8) -> io::Result<()> {
    let mode = shared.load(Ordering::SeqCst);
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(REPLY_TIMEOUT))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
    let mut headers = Vec::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }

        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().to_string();
            if name == "content-length" {
                length = value.parse().unwrap_or(0);
            }

            headers.push((name, value));
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let write = String::from_utf8_lossy(&body).contains("\"remember\"");
    if mode == SLOW || (mode == SLOW_WRITES && write) {
        let until = Instant::now() + SLOW_DELAY;
        while shared.load(Ordering::SeqCst) == mode && Instant::now() < until {
            thread::sleep(Duration::from_millis(10));
        }
    }

    let gateway = (
        502,
        "text/html".to_string(),
        "<html>Bad Gateway</html>".to_string(),
        false,
    );
    let (status, kind, text, from_brain) = if mode == DOWN {
        gateway
    } else if mode == FAIL_WRITES && write {
        (
            500,
            "application/json".to_string(),
            "{\"error\":\"internal\"}".to_string(),
            true,
        )
    } else {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(REPLY_TIMEOUT))
            .build()
            .into();
        let mut req = agent.post(format!("{upstream}{path}"));
        for (name, value) in &headers {
            if matches!(
                name.as_str(),
                "authorization" | "content-type" | "accept" | "mcp-protocol-version"
            ) {
                req = req.header(name.as_str(), value.as_str());
            }
        }
        let mut response = req.send(&body[..]).map_err(io::Error::other)?;
        let status = response.status().as_u16();
        let kind = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/json")
            .to_string();
        let from_brain = response.headers().contains_key(BRAIN_HEADER);
        let text = response
            .body_mut()
            .read_to_string()
            .map_err(io::Error::other)?;
        if mode == APPLY_THEN_502 {
            gateway
        } else {
            (status, kind, text, from_brain && mode != NO_HEADER)
        }
    };
    let marker = if from_brain {
        format!("{BRAIN_HEADER}: 1\r\n")
    } else {
        String::new()
    };
    let mut out = stream;
    write!(
        out,
        "HTTP/1.1 {status} X\r\n{marker}content-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
        text.len()
    )?;
    out.flush()
}

fn spooled(state: &Path) -> Vec<PathBuf> {
    let Ok(files) = fs::read_dir(state.join("spool/writes")) else {
        return Vec::new();
    };
    files
        .flatten()
        .map(|file| file.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect()
}

/// Markdown files under the vault whose text contains `needle`
fn notes_with(root: &Path, needle: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut dirs = vec![root.join("vault")];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|ext| ext == "md")
                && fs::read_to_string(&path).is_ok_and(|text| text.contains(needle))
            {
                out.push(path);
            }
        }
    }
    out
}

/// Every text part of a tool reply. The parts after the first are the bridge's notices
fn texts(reply: &Value) -> Vec<String> {
    reply["result"]["content"]
        .as_array()
        .unwrap_or_else(|| panic!("no content in {reply}"))
        .iter()
        .map(|part| part["text"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn assert_queued(text: &str) {
    assert!(
        text.starts_with("queued, sending to brain in the background (") && !text.contains("saved"),
        "{text}"
    );
}

/// Waits for the background sender, which has no reply to wait on
fn eventually(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + REPLY_TIMEOUT * 2;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(50));
    }
}

fn behind_proxy() -> (Tree, Proxy, PathBuf, PathBuf) {
    let tree = tree();
    let proxy = Proxy::start(&tree.base);
    let state = tree.root.join("state");
    let cwd = tree.root.join("outside");
    fs::create_dir_all(&cwd).unwrap();
    (tree, proxy, state, cwd)
}

#[test]
fn a_write_while_brain_is_down_is_saved_and_sent_once_it_is_back() {
    let (tree, proxy, state, cwd) = behind_proxy();
    let mut agent = Agent::start_with(&proxy.base, &tree.token, &cwd, &state);
    agent.initialize();
    assert!(agent.list(2)["result"]["tools"].is_array());

    proxy.set(DOWN);
    let text = agent.ok(
        3,
        "remember",
        &json!({ "name": "spooled-note", "body": "spoolword stays safe\n" }),
    );
    assert_queued(&text);
    let files = spooled(&state);
    assert_eq!(files.len(), 1, "{files:?}");
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&files[0]), 0o600);
    assert_eq!(mode(&state.join("spool/writes")), 0o700);
    let saved: Value = serde_json::from_slice(&fs::read(&files[0]).unwrap()).unwrap();
    assert_eq!(saved["path"], json!("mcp"));
    assert_eq!(saved["body"]["params"]["name"], json!("remember"));
    assert!(saved["body"]["params"]["arguments"]["idempotency_key"].is_string());
    assert!(!fs::read_to_string(&files[0]).unwrap().contains(&tree.token));
    assert_eq!(notes_with(&tree.root, "spoolword"), Vec::<PathBuf>::new());

    let read = agent.call(4, "search", &json!({ "query": "spoolword" }));
    assert_eq!(
        read["error"]["message"],
        json!("brain is unreachable, writes are queued locally"),
        "{read}"
    );

    proxy.set(PASS);
    assert!(agent.list(5)["result"]["tools"].is_array());
    eventually("the spool kept the write", || spooled(&state).is_empty());
    assert_eq!(notes_with(&tree.root, "spoolword").len(), 1);
    let log = fs::read_to_string(state.join("collect.log")).unwrap();
    assert!(log.contains(" spooled write/"), "{log}");
    assert!(log.contains(" flushed write/"), "{log}");
}

#[test]
fn a_write_the_server_applied_before_a_502_is_not_written_twice() {
    let (tree, proxy, state, cwd) = behind_proxy();
    let mut agent = Agent::start_with(&proxy.base, &tree.token, &cwd, &state);
    agent.initialize();

    proxy.set(APPLY_THEN_502);
    let text = agent.ok(
        2,
        "remember",
        &json!({ "name": "twice-note", "body": "twiceword lands once\n" }),
    );
    assert_queued(&text);
    eventually("the server never got the write", || {
        notes_with(&tree.root, "twiceword").len() == 1
    });

    proxy.set(PASS);
    agent.list(3);
    eventually("the spool kept the write", || spooled(&state).is_empty());
    assert!(!state.join("spool/rejected/writes").exists());
    assert_eq!(notes_with(&tree.root, "twiceword").len(), 1);
}

#[test]
fn a_spooled_first_task_creates_the_project_todo_and_lands_once() {
    let (tree, proxy, state, cwd) = behind_proxy();
    let mut agent = Agent::start_with(&proxy.base, &tree.token, &cwd, &state);
    agent.initialize();
    let todo = tree.root.join("vault/projects/project-b/todo.md");
    let target = "vault/projects/project-b/todo.md";

    // The server applies the write and the bridge never hears of it, so the spool sends it again
    proxy.set(APPLY_THEN_502);
    let text = agent.ok(
        2,
        "task_add",
        &json!({ "target": target, "text": "firstword" }),
    );
    assert_queued(&text);
    eventually("the server never got the task", || todo.exists());
    proxy.set(DOWN);
    let text = agent.ok(
        3,
        "task_add",
        &json!({ "target": target, "text": "secondword" }),
    );
    assert_queued(&text);

    proxy.set(PASS);
    agent.list(4);
    eventually("the spool kept the tasks", || spooled(&state).is_empty());
    assert!(!state.join("spool/rejected/writes").exists());
    let text = fs::read_to_string(&todo).unwrap();
    for word in ["firstword", "secondword"] {
        assert_eq!(text.matches(word).count(), 1, "{text}");
    }
    let tasks = texts(&agent.call(5, "tasks", &json!({ "project": "project-b" })));
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert!(tasks[0].contains("firstword") && tasks[0].contains("secondword"));
}

#[test]
fn a_spooled_edit_with_a_stale_rev_ends_in_the_inbox() {
    let (tree, proxy, state, cwd) = behind_proxy();
    let mut agent = Agent::start_with(&proxy.base, &tree.token, &cwd, &state);
    agent.initialize();
    let created: Value = ureq::post(format!("{}/api/remember", tree.base))
        .header("authorization", &format!("Bearer {}", tree.token))
        .send_json(json!({
            "name": "target-note", "body": "## Note\n\nfirst\n", "scope": "global",
            "agent": "other", "session": "s", "idempotency_key": "create"
        }))
        .unwrap()
        .body_mut()
        .read_json()
        .unwrap();
    let id = created["id"].as_str().unwrap().to_string();
    let rev = created["rev"].as_i64().unwrap();
    let path = created["path"].as_str().unwrap().to_string();
    let target = tree.root.join(&path);

    proxy.set(DOWN);
    let text = agent.ok(
        3,
        "edit",
        &json!({ "id": id, "rev": rev, "section": "Note", "body": "lateword from the spool" }),
    );
    assert_queued(&text);

    // Someone else edits the note while the edit waits in the spool
    let bumped: Value = ureq::post(format!("{}/api/edit", tree.base))
        .header("authorization", &format!("Bearer {}", tree.token))
        .send_json(json!({
            "id": id, "rev": rev, "section": "Note", "body": "second",
            "agent": "other", "session": "s", "idempotency_key": "bump"
        }))
        .unwrap()
        .body_mut()
        .read_json()
        .unwrap();
    assert_eq!(bumped["rev"], json!(rev + 1));
    let before = fs::read_to_string(&target).unwrap();

    proxy.set(PASS);
    agent.list(4);
    eventually("the spool kept the write", || spooled(&state).is_empty());
    assert!(!state.join("spool/rejected/writes").exists());
    assert_eq!(fs::read_to_string(&target).unwrap(), before);
    let parked = notes_with(&tree.root, "lateword");
    assert_eq!(parked.len(), 1, "{parked:?}");
    let note = fs::read_to_string(&parked[0]).unwrap();
    assert!(note.contains(&path), "{note}");
    let log = fs::read_to_string(state.join("collect.log")).unwrap();
    assert!(log.contains(" conflict write/"), "{log}");

    // The agent that made the edit learns on its next call, once, that it was parked and not applied
    let next = texts(&agent.call(5, "search", &json!({ "query": "boostword" })));
    assert_eq!(next.len(), 2, "{next:?}");
    let told = format!(
        "brain did not apply an earlier edit of this session, the note changed after the rev you read: edit {id}. Its body is parked in inbox/conflict-"
    );
    assert!(next[1].starts_with(&told), "{next:?}");
    let after = texts(&agent.call(6, "search", &json!({ "query": "boostword" })));
    assert_eq!(after.len(), 1, "{after:?}");
    let markers = fs::read_dir(state.join("spool/parked")).unwrap().count();
    assert_eq!(markers, 0, "the marker stays after the agent was told");
}

#[test]
fn an_agent_that_starts_while_brain_is_down_still_gets_its_tools() {
    let (tree, proxy, state, cwd) = behind_proxy();
    let mut first = Agent::start_with(&proxy.base, &tree.token, &cwd, &state);
    first.initialize();
    let listed = first.list(2);
    drop(first);
    // The version the server chose, which a later session sends before the server answers
    assert_eq!(
        Spool::new(state.clone()).protocol().as_deref(),
        Some("2025-06-18")
    );

    proxy.set(DOWN);
    let mut agent = Agent::start_with(&proxy.base, &tree.token, &cwd, &state);
    agent.initialize();
    assert_eq!(agent.list(2)["result"], listed["result"]);
    let text = agent.ok(
        3,
        "handoff",
        &json!({ "project": "alpha", "body": "handword\n" }),
    );
    assert_queued(&text);
    assert_eq!(spooled(&state).len(), 1);
}

#[test]
fn a_write_returns_at_once_while_a_slow_server_takes_it() {
    let (tree, proxy, state, cwd) = behind_proxy();
    let mut agent = Agent::start_with(&proxy.base, &tree.token, &cwd, &state);
    agent.initialize();
    // A round trip, so the bridge is done with the `initialized` notification
    assert!(agent.list(2)["result"]["tools"].is_array());

    proxy.set(SLOW);
    let started = Instant::now();
    let text = agent.ok(
        3,
        "remember",
        &json!({ "name": "slow-note", "body": "slowword arrives later\n" }),
    );
    assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
    assert_queued(&text);
    assert_eq!(notes_with(&tree.root, "slowword"), Vec::<PathBuf>::new());
    proxy.set(PASS);

    eventually("the note never landed", || {
        notes_with(&tree.root, "slowword").len() == 1
    });
    eventually("the spool kept the write", || spooled(&state).is_empty());
}

#[test]
fn a_read_never_sends_the_spool_and_answers_hits_at_once_beside_a_held_write() {
    let (tree, proxy, state, cwd) = behind_proxy();
    let mut agent = Agent::start_with(&proxy.base, &tree.token, &cwd, &state);
    agent.initialize();
    assert!(agent.list(2)["result"]["tools"].is_array());

    // The server is up and holds every write for 30 s, and no send has failed, so `down` is clear
    proxy.set(SLOW_WRITES);
    let spool = Spool::new(state.clone());
    let write = SpooledWrite {
        path: "mcp".into(),
        protocol: None,
        body: json!({
            "jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": { "name": "remember", "arguments": {
                "name": "kept-note", "body": "keptword stays\n", "idempotency_key": "kept"
            } }
        }),
    };
    spool.store_write("kept", &write).unwrap();

    let begun = Instant::now();
    let hits = agent.search(3, &json!({ "query": "boostword" }));
    assert!(begun.elapsed() < NO_WAIT, "{:?}", begun.elapsed());
    assert_eq!(hits.len(), 2, "{hits:?}");
    assert_eq!(spooled(&state).len(), 1);
}

#[test]
fn a_write_that_always_gets_a_500_never_makes_reads_unreachable() {
    let (tree, proxy, state, cwd) = behind_proxy();
    let mut agent = Agent::start_with(&proxy.base, &tree.token, &cwd, &state);
    agent.initialize();
    assert!(agent.list(2)["result"]["tools"].is_array());

    proxy.set(FAIL_WRITES);
    assert_queued(&agent.ok(
        3,
        "remember",
        &json!({ "name": "poison-note", "body": "poisonword stays\n" }),
    ));
    let log = state.join("collect.log");
    eventually("the sender never tried", || {
        fs::read_to_string(&log).is_ok_and(|text| text.contains(" failed write/"))
    });

    let begun = Instant::now();
    let hits = agent.search(4, &json!({ "query": "boostword" }));
    assert_eq!(hits.len(), 2, "{hits:?}");
    assert!(agent.list(5)["result"]["tools"].is_array());
    agent.initialize();
    assert!(begun.elapsed() < NO_WAIT, "{:?}", begun.elapsed());
    assert_eq!(spooled(&state).len(), 1);
}

#[test]
fn a_bridge_newer_than_the_server_still_reads_and_its_writes_wait() {
    let (tree, proxy, state, cwd) = behind_proxy();
    proxy.set(NO_HEADER);
    let mut agent = Agent::start_with(&proxy.base, &tree.token, &cwd, &state);
    agent.initialize();
    assert!(agent.list(2)["result"]["tools"].is_array());
    let hits = agent.search(3, &json!({ "query": "boostword" }));
    assert_eq!(hits.len(), 2, "{hits:?}");

    assert_queued(&agent.ok(
        4,
        "remember",
        &json!({ "name": "old-server-note", "body": "oldserverword stays\n" }),
    ));
    let log = state.join("collect.log");
    eventually("the sender never tried", || {
        fs::read_to_string(&log).is_ok_and(|text| text.contains(" failed write/"))
    });
    assert_eq!(spooled(&state).len(), 1);

    // The relay applied the write, and the key makes the resend harmless
    proxy.set(PASS);
    eventually("the write never left the spool", || {
        spooled(&state).is_empty()
    });
    assert_eq!(notes_with(&tree.root, "oldserverword").len(), 1);
}

#[test]
fn a_read_answers_unreachable_at_once_while_brain_refuses_connections() {
    let (tree, proxy, state, cwd) = behind_proxy();
    let mut agent = Agent::start_with(&proxy.base, &tree.token, &cwd, &state);
    agent.initialize();
    assert!(agent.list(2)["result"]["tools"].is_array());

    proxy.set(REFUSE);
    assert_queued(&agent.ok(
        3,
        "remember",
        &json!({ "name": "down-note", "body": "downword stays\n" }),
    ));
    let log = state.join("collect.log");
    eventually("the sender never tried", || {
        fs::read_to_string(&log).is_ok_and(|text| text.contains(" failed write/"))
    });

    // This read finds the port closed, which marks brain down and starts the probe interval
    let read = agent.call(4, "search", &json!({ "query": "downword" }));
    let message = read["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("unreachable"), "{read}");

    // Every request now waits 30 s, as on a host that drops packets, and the next read skips it
    proxy.set(SLOW);
    let begun = Instant::now();
    let read = agent.call(5, "search", &json!({ "query": "downword" }));
    assert!(begun.elapsed() < NO_WAIT, "{:?}", begun.elapsed());
    let message = read["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("unreachable"), "{read}");
}

#[test]
fn a_read_never_waits_for_a_send_that_holds_the_spool() {
    let (tree, _proxy, state, cwd) = behind_proxy();
    let mut agent = Agent::start_with(&tree.base, &tree.token, &cwd, &state);
    agent.initialize();
    assert!(agent.list(2)["result"]["tools"].is_array());
    let spool = Spool::new(state.clone());
    let write = SpooledWrite {
        path: "mcp".into(),
        protocol: None,
        body: json!({
            "jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": { "name": "remember", "arguments": {
                "name": "held-note", "body": "heldword\n", "idempotency_key": "held"
            } }
        }),
    };
    spool.store_write("held", &write).unwrap();

    // Another flush holds the spool lock for a 30 s send. Dropping `stop`, also on a panic, ends it
    let (stop, stopped) = mpsc::channel::<()>();
    let (sending, started) = mpsc::channel::<()>();
    let holder = spool;
    let held = thread::spawn(move || {
        holder.flush_writes(&|_| {
            let _ = sending.send(());
            let _ = stopped.recv_timeout(SLOW_DELAY);
            Err(Unreachable("held".into()).into())
        })
    });
    started
        .recv_timeout(REPLY_TIMEOUT)
        .expect("the held send never started");

    let begun = Instant::now();
    let hits = agent.search(3, &json!({ "query": "boostword" }));
    let took = begun.elapsed();
    assert!(took < NO_WAIT, "{took:?}");
    assert_eq!(hits.len(), 2, "{hits:?}");

    drop(stop);
    held.join().unwrap();
    agent.list(4);
    eventually("the spool kept the write", || spooled(&state).is_empty());
}

#[test]
fn writes_through_a_server_restart_land_once_and_never_wait() {
    let mut tree = tree();
    let state = tree.root.join("state");
    let cwd = tree.root.join("outside");
    fs::create_dir_all(&cwd).unwrap();
    let mut agent = Agent::start_with(&tree.base, &tree.token, &cwd, &state);
    agent.initialize();
    let (base, token, config_home) = (
        tree.base.clone(),
        tree.token.clone(),
        tree.root.join("config"),
    );
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_brain"))
            .args(args)
            .current_dir(&cwd)
            .env("BRAIN_URL", &base)
            .env("BRAIN_TOKEN", &token)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("BRAIN_STATE_DIR", &state)
            .output()
            .unwrap()
    };
    agent.ok(
        2,
        "remember",
        &json!({ "name": "outage-up", "body": "outageword0 before\n" }),
    );
    eventually("the first write never landed", || {
        spooled(&state).is_empty() && notes_with(&tree.root, "outageword0").len() == 1
    });

    tree.stop();
    let black_hole = BlackHole::start(&tree.base);
    let mut slow = Vec::new();
    let mut timed = |what: &str, took: Duration| {
        if took > NO_WAIT {
            slow.push(format!("{what} took {took:?}"));
        }
    };
    let start = Instant::now();
    let text = agent.ok(
        3,
        "remember",
        &json!({ "name": "outage-down", "body": "outageword1 while down\n" }),
    );
    timed("bridge remember", start.elapsed());
    assert_queued(&text);
    let start = Instant::now();
    let text = agent.ok(
        4,
        "handoff",
        &json!({ "project": "alpha", "body": "outageword2 handoff\n" }),
    );
    timed("bridge handoff", start.elapsed());
    assert_queued(&text);
    // The CLI pays for its own process start, which the budget leaves room for
    let start = Instant::now();
    let out = cli(&[
        "remember",
        "--name",
        "outage-cli",
        "--body",
        "outageword3 cli",
    ]);
    timed("cli remember", start.elapsed());
    assert!(out.status.success(), "{out:?}");
    assert_queued(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(spooled(&state).len(), 3);

    black_hole.close();
    tree.start();
    // The background senders drain the spool once the server is back
    let start = Instant::now();
    let text = agent.ok(
        5,
        "remember",
        &json!({ "name": "outage-back", "body": "outageword4 after\n" }),
    );
    timed("bridge remember after the restart", start.elapsed());
    assert_queued(&text);
    let out = cli(&[
        "remember",
        "--name",
        "outage-cli-back",
        "--body",
        "outageword5 cli",
    ]);
    assert!(out.status.success(), "{out:?}");
    eventually("the spool never drained", || spooled(&state).is_empty());
    for i in 0..6 {
        let word = format!("outageword{i}");
        eventually(&word, || !notes_with(&tree.root, &word).is_empty());
        assert_eq!(notes_with(&tree.root, &word).len(), 1, "{word}");
    }
    assert!(!state.join("spool/rejected/writes").exists());
    assert!(slow.is_empty(), "{slow:?}");
}

#[test]
fn handoff_with_no_body_reads_the_handoff_and_writes_nothing() {
    let (tree, _proxy, state, cwd) = behind_proxy();
    let mut agent = Agent::start_with(&tree.base, &tree.token, &cwd, &state);
    agent.initialize();
    assert!(agent.list(2)["result"]["tools"].is_array());
    let cli = |project: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_brain"))
            .args(["handoff", "--project", project])
            .current_dir(&cwd)
            .env("BRAIN_URL", &tree.base)
            .env("BRAIN_TOKEN", &tree.token)
            .env("XDG_CONFIG_HOME", tree.root.join("config"))
            .env("BRAIN_STATE_DIR", &state)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    let none = agent.ok(3, "handoff", &json!({ "project": "alpha" }));
    assert_eq!(none, "no handoff for project alpha");
    assert_eq!(cli("alpha").trim(), "no handoff for project alpha");
    assert_eq!(spooled(&state), Vec::<PathBuf>::new());

    assert_queued(&agent.ok(
        4,
        "handoff",
        &json!({ "project": "alpha", "body": "readword is the state\n" }),
    ));
    eventually("the handoff never landed", || {
        spooled(&state).is_empty() && notes_with(&tree.root, "readword").len() == 1
    });

    // A read leaves the rev where the one write put it
    for id in 5..7 {
        let text = agent.ok(id, "handoff", &json!({ "project": "alpha" }));
        let note: Value = serde_json::from_str(&text).unwrap_or_else(|err| panic!("{err}: {text}"));
        assert_eq!(note["path"], json!("vault/projects/alpha/handoff.md"));
        assert_eq!(note["rev"], json!(1), "{note}");
        assert!(note["updated"].is_string(), "{note}");
        let body = note["body"].as_str().unwrap_or_default();
        assert!(body.contains("readword is the state"), "{note}");
        assert!(body.contains("agent"), "{note}");
    }
    let printed = cli("alpha");
    assert!(printed.contains("readword is the state"), "{printed}");
    assert!(printed.contains("rev: 1"), "{printed}");
    assert_eq!(spooled(&state), Vec::<PathBuf>::new());
    assert!(!state.join("spool/rejected/writes").exists());
}

#[test]
fn a_write_that_lacks_a_required_argument_gets_a_tool_error_and_is_never_spooled() {
    let (tree, _proxy, state, cwd) = behind_proxy();
    let mut agent = Agent::start_with(&tree.base, &tree.token, &cwd, &state);
    agent.initialize();
    assert!(agent.list(2)["result"]["tools"].is_array());

    let cases = [
        (
            "handoff",
            json!({ "body": "lostword\n" }),
            "handoff needs project, nothing was saved",
        ),
        (
            "remember",
            json!({ "name": "lost-note", "body": null }),
            "remember needs body, nothing was saved",
        ),
    ];
    for (id, (tool, args, want)) in (3..).zip(cases) {
        let reply = agent.call(id, tool, &args);
        assert_eq!(reply["result"]["isError"], json!(true), "{reply}");
        assert_eq!(reply["result"]["content"][0]["text"], json!(want));
    }
    assert_eq!(spooled(&state), Vec::<PathBuf>::new());
    assert!(!state.join("spool/rejected").exists());
    assert_eq!(notes_with(&tree.root, "lostword"), Vec::<PathBuf>::new());
}

#[test]
fn a_write_the_server_refuses_is_told_to_the_agent_on_its_next_call_once() {
    let (tree, _proxy, state, cwd) = behind_proxy();
    let mut agent = Agent::start_with(&tree.base, &tree.token, &cwd, &state);
    agent.initialize();
    assert!(agent.list(2)["result"]["tools"].is_array());

    // Every required argument is there, so only the server can tell that the note does not exist
    assert_queued(&agent.ok(
        3,
        "edit",
        &json!({
            "id": "index:999999", "rev": 1, "body": "refusedword", "idempotency_key": "reused-key"
        }),
    ));
    let rejected = state.join("spool/rejected/writes");
    eventually("the server never refused the edit", || {
        spooled(&state).is_empty()
            && fs::read_dir(&rejected).is_ok_and(|files| {
                files
                    .flatten()
                    .any(|file| file.path().extension().is_some_and(|ext| ext == "json"))
            })
    });

    let next = texts(&agent.call(4, "search", &json!({ "query": "boostword" })));
    assert_eq!(next.len(), 2, "{next:?}");
    let told = "brain refused an earlier write of this session, it is not saved: edit index:999999: not found";
    assert!(next[1].starts_with(told), "{next:?}");

    let after = texts(&agent.call(5, "search", &json!({ "query": "boostword" })));
    assert_eq!(after.len(), 1, "{after:?}");

    // The fixed call reuses the key and lands, and the rejected copy of the first is not told for it
    let fixed = agent.call(
        6,
        "remember",
        &json!({ "name": "fixed-note", "body": "fixedword lands\n", "idempotency_key": "reused-key" }),
    );
    assert_eq!(texts(&fixed).len(), 1, "{fixed}");
    eventually("the fixed write never landed", || {
        spooled(&state).is_empty() && notes_with(&tree.root, "fixedword").len() == 1
    });
    for id in 7..9 {
        let later = texts(&agent.call(id, "search", &json!({ "query": "boostword" })));
        assert_eq!(later.len(), 1, "{later:?}");
    }
}

#[test]
fn a_handoff_with_a_blank_body_gets_a_tool_error_and_is_never_spooled() {
    let (tree, _proxy, state, cwd) = behind_proxy();
    let mut agent = Agent::start_with(&tree.base, &tree.token, &cwd, &state);
    agent.initialize();
    assert!(agent.list(2)["result"]["tools"].is_array());

    for (id, body) in (3..).zip(["", " \n\t"]) {
        let reply = agent.call(id, "handoff", &json!({ "project": "alpha", "body": body }));
        assert_eq!(reply["result"]["isError"], json!(true), "{reply}");
        assert_eq!(
            reply["result"]["content"][0]["text"],
            json!("handoff body is empty, nothing was saved. Leave body out to read the handoff")
        );
    }
    assert_eq!(spooled(&state), Vec::<PathBuf>::new());
    assert!(!state.join("spool/rejected").exists());
    // A null body is still the read
    let none = agent.ok(5, "handoff", &json!({ "project": "alpha", "body": null }));
    assert_eq!(none, "no handoff for project alpha");
}

fn review_args(session: &str, went: &str) -> Value {
    json!({
        "project": "alpha", "session": session, "agent": "codex", "model": "gpt-5",
        "went": went, "worries": "The retry path has no test"
    })
}

#[test]
fn a_session_review_never_waits_for_a_stalled_brain_or_holds_the_end_of_the_session() {
    let (mut tree, _proxy, state, cwd) = behind_proxy();
    let quiet = Path::new("/usr/bin/true");
    let mut agent = Agent::start_exe(&tree.base, &tree.token, &cwd, &state, quiet);
    agent.initialize();
    assert!(agent.list(2)["result"]["tools"].is_array());

    tree.stop();
    let stalled = BlackHole::start(&tree.base);
    let start = Instant::now();
    assert_queued(&agent.ok(
        3,
        "session_review",
        &review_args("s1", "reviewword, I read the wrong log"),
    ));
    drop(agent.child.stdin.take());
    while agent.child.try_wait().unwrap().is_none() {
        assert!(start.elapsed() < NO_WAIT, "the bridge held the session");
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(spooled(&state).len(), 1);

    stalled.close();
    tree.start();
    let mut next = Agent::start_exe(&tree.base, &tree.token, &cwd, &state, quiet);
    next.initialize();
    eventually("the review never landed", || {
        spooled(&state).is_empty() && notes_with(&tree.root, "reviewword").len() == 1
    });
}

#[test]
fn a_bad_session_review_is_refused_at_once_and_never_spooled() {
    let (tree, _proxy, state, cwd) = behind_proxy();
    let mut agent = Agent::start_with(&tree.base, &tree.token, &cwd, &state);
    agent.initialize();
    assert!(agent.list(2)["result"]["tools"].is_array());
    for (id, went, why) in [
        (3, " ".to_string(), "went is empty"),
        (4, "x".repeat(401), "has 401 characters, the most is 400"),
    ] {
        let reply = agent.call(id, "session_review", &review_args("s1", &went));
        assert_eq!(reply["result"]["isError"], json!(true), "{reply}");
        let text = &texts(&reply)[0];
        assert!(text.contains(why), "{text}");
        assert!(text.ends_with("nothing was saved"), "{text}");
    }
    assert_eq!(spooled(&state), Vec::<PathBuf>::new());
}

#[test]
fn a_server_with_no_session_review_refuses_it_once_and_the_client_keeps_the_text() {
    let mut tree = tree();
    // A group that is off answers as a server from before the tool does, with an unknown tool
    tree.stop();
    tree.config
        .mcp
        .tools
        .retain(|group| group.as_str() != "reviews");
    tree.start();
    let cwd = tree.root.join("outside");
    fs::create_dir_all(&cwd).unwrap();

    // The client knows the server's list, so it queues nothing
    let state = tree.root.join("state-listed");
    let mut agent = Agent::start_with(&tree.base, &tree.token, &cwd, &state);
    agent.initialize();
    let list = agent.list(2)["result"]["tools"].to_string();
    assert!(!list.contains("session_review"), "{list}");
    let reply = agent.call(3, "session_review", &review_args("s1", "keptword"));
    assert_eq!(reply["result"]["isError"], json!(true), "{reply}");
    assert!(
        texts(&reply)[0].contains("takes no session_review, nothing was saved"),
        "{reply}"
    );
    assert_eq!(spooled(&state), Vec::<PathBuf>::new());

    // The client never saw a list, so the server refuses the queued write
    let state = tree.root.join("state-unlisted");
    let mut agent = Agent::start_with(&tree.base, &tree.token, &cwd, &state);
    agent.initialize();
    assert_queued(&agent.ok(2, "session_review", &review_args("s1", "keptword")));
    let rejected = state.join("spool/rejected/writes");
    eventually("the server never refused the review", || {
        spooled(&state).is_empty() && rejected.is_dir()
    });
    let kept = fs::read_dir(&rejected)
        .unwrap()
        .flatten()
        .filter_map(|file| fs::read_to_string(file.path()).ok())
        .any(|text| text.contains("keptword"));
    assert!(kept, "the refused review is gone");
    let told = texts(&agent.call(3, "search", &json!({ "query": "boostword" })));
    assert!(
        told[1].starts_with(
            "brain refused an earlier write of this session, it is not saved: session_review alpha:"
        ) && told[1].contains("tool not found"),
        "{told:?}"
    );
    let after = texts(&agent.call(4, "search", &json!({ "query": "boostword" })));
    assert_eq!(after.len(), 1, "{after:?}");
}

/// Kills the process whose pid a fake indexer wrote, also when the test panics
struct KillPid(PathBuf);

impl Drop for KillPid {
    fn drop(&mut self) {
        if let Ok(pid) = fs::read_to_string(&self.0) {
            let _ = Command::new("kill").arg("-9").arg(pid.trim()).status();
        }
    }
}

/// The views `code.db` holds for a worktree, or 0 before the indexer made it
fn code_views(state: &Path, worktree: &Path) -> i64 {
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        state.join("code.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ) else {
        return 0;
    };
    conn.query_row(
        "SELECT count(*) FROM views WHERE worktree = ?1",
        [worktree.to_string_lossy()],
        |row| row.get(0),
    )
    .unwrap_or(0)
}

#[test]
fn an_agent_in_a_new_repo_gets_it_indexed_in_the_background_and_never_waits() {
    let tree = tree();
    let repo = tree.root.join("code-repo");
    write(&repo.join("src/lib.rs"), "pub fn indexed_fn() {}\n");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "first"]);
    let repo = fs::canonicalize(&repo).unwrap();

    // An indexer that never finishes must not hold up any call
    let slow = tree.root.join("slow-brain");
    let pid = tree.root.join("slow.pid");
    let args = tree.root.join("slow.args");
    write(
        &slow,
        &format!(
            "#!/bin/sh\necho $$ > '{}'\necho \"$@\" > '{}'\nexec sleep {}\n",
            pid.display(),
            args.display(),
            BLOCKED.as_secs()
        ),
    );
    fs::set_permissions(&slow, fs::Permissions::from_mode(0o755)).unwrap();
    let _kill = KillPid(pid);
    let state = tree.root.join("slow-state");
    let mut agent = Agent::start_exe(&tree.base, &tree.token, &repo, &state, &slow);
    let start = Instant::now();
    agent.initialize();
    let tools = agent.list(2);
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    for name in TOOLS {
        assert!(names.contains(&name), "{name} in {names:?}");
    }
    assert!(
        start.elapsed() < NO_WAIT,
        "the bridge waited {:?} on the indexer",
        start.elapsed()
    );
    eventually("the bridge never started the indexer", || {
        fs::read_to_string(&args).is_ok_and(|text| text.starts_with("code index"))
    });
    drop(agent);

    // The real indexer leaves a view of the repo in code.db, and nothing in the repo
    let state = tree.root.join("state");
    let mut agent = Agent::start_with(&tree.base, &tree.token, &repo, &state);
    agent.initialize();
    eventually("the background indexer never stored the repo", || {
        code_views(&state, &repo) == 1
    });
    let out = Command::new("git")
        .args(["status", "--porcelain", "--ignored"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "",
        "a file appeared in the repo"
    );
}

#[test]
fn the_code_tools_answer_from_the_bridges_repo_also_with_the_server_down() {
    let tree = tree();
    let repo = tree.root.join("code-tools-repo");
    write(
        &repo.join("src/store.rs"),
        "pub struct Store;\n\npub fn open_store() -> Store {\n    Store\n}\n",
    );
    write(
        &repo.join("src/main.rs"),
        "fn main() {\n    let _s = open_store();\n}\n",
    );
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "first"]);
    let repo = fs::canonicalize(&repo).unwrap();

    // No background indexer, so the first call parses the repo itself
    let state = tree.root.join("code-tools-state");
    let mut agent = Agent::start_exe(
        "http://127.0.0.1:1",
        &tree.token,
        &repo,
        &state,
        Path::new("/usr/bin/true"),
    );
    agent.initialize();
    // No list was ever saved, so the list reports the outage and the code tools still answer
    let listed = agent.list(2);
    assert_eq!(listed["error"]["code"], json!(-32603), "{listed}");

    let text = |reply: &Value| {
        assert_eq!(reply["result"]["isError"], json!(false), "{reply}");
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let found = text(&agent.call(3, "code_where", &json!({ "symbol": "open_store" })));
    assert_eq!(
        found,
        "src/store.rs:3 function pub fn open_store() -> Store {\nindex: complete"
    );
    let refs = text(&agent.call(4, "code_refs", &json!({ "symbol": "open_store" })));
    assert!(
        refs.contains("src/main.rs:2 let _s = open_store();"),
        "{refs}"
    );
    let related = text(&agent.call(5, "code_related", &json!({ "file": "src/main.rs" })));
    assert!(related.contains("src/store.rs: open_store"), "{related}");
    let map = text(&agent.call(6, "code_map", &json!({ "budget": 256 })));
    assert!(map.starts_with("src/store.rs:\n"), "{map}");

    let missing = agent.call(7, "code_where", &json!({}));
    assert_eq!(missing["result"]["isError"], json!(true), "{missing}");
}

/// The `instructions` an `initialize` from a client of this name gets, if any
fn instructions_for(client: &str) -> Option<String> {
    let tree = tree();
    let worktree = worktree_of_project_a(&tree.root);
    let mut agent = Agent::start(&tree.base, &tree.token, &worktree);
    agent.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": client, "version": "1.0" }
        }
    }));
    let reply = agent.reply();
    reply["result"]["instructions"].as_str().map(str::to_string)
}

#[test]
fn a_client_with_no_start_hook_gets_the_map_in_its_instructions() {
    let text = instructions_for("some-worker").expect("instructions");
    assert!(text.contains("call code_map first"), "{text}");
    assert!(text.contains("repo map: indexing started"), "{text}");

    // Claude, Codex, opencode and pi get theirs from the hook, so the bridge adds nothing
    for client in ["claude-code", "codex-mcp-client", "opencode", "pi"] {
        let text = instructions_for(client).unwrap_or_default();
        assert!(!text.contains("code_map"), "{client}: {text}");
    }
}

/// What the stub answers to one MCP method
enum Reply {
    Never,
    After {
        delay: Duration,
        status: u16,
        body: String,
        brain: bool,
    },
}

/// An HTTP server in brain's place that answers each post by its JSON-RPC method
struct Stub {
    base: String,
    stop: Arc<AtomicBool>,
}

impl Stub {
    fn start(answer: fn(&str, Option<&str>) -> Reply) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let stopped = Arc::clone(&stopped);
                        thread::spawn(move || {
                            let _ = stub_answer(stream, answer, &stopped);
                        });
                    }
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Self { base, stop }
    }
}

/// The flag stops the accept loop and every held connection, also when a test panics
impl Drop for Stub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn stub_answer(
    stream: TcpStream,
    answer: fn(&str, Option<&str>) -> Reply,
    stopped: &AtomicBool,
) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(REPLY_TIMEOUT))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut length = 0;
    let mut protocol = None;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }

        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("mcp-protocol-version")
        {
            protocol = Some(value.trim().to_string());
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let message: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let (delay, status, text, brain) = match answer(
        message["method"].as_str().unwrap_or_default(),
        protocol.as_deref(),
    ) {
        Reply::Never => (BLOCKED, 0, String::new(), false),
        Reply::After {
            delay,
            status,
            body,
            brain,
        } => (delay, status, body, brain),
    };
    let until = Instant::now() + delay;
    while !stopped.load(Ordering::SeqCst) && Instant::now() < until {
        thread::sleep(Duration::from_millis(10));
    }
    if status == 0 || stopped.load(Ordering::SeqCst) {
        return Ok(());
    }

    let text = text
        .replace("ID", &message["id"].to_string())
        .replace("HEADER", protocol.as_deref().unwrap_or("none"));
    let kind = if text.starts_with('<') {
        "text/html"
    } else {
        "application/json"
    };
    let marker = if brain {
        format!("{BRAIN_HEADER}: 1\r\n")
    } else {
        String::new()
    };
    let mut out = stream;
    write!(
        out,
        "HTTP/1.1 {status} X\r\n{marker}content-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
        text.len()
    )?;
    out.flush()
}

/// A JSON-RPC reply to `id`, with exactly one of a result and an error
fn assert_answers(line: &str, id: i64) -> Value {
    let reply: Value =
        serde_json::from_str(line).unwrap_or_else(|err| panic!("not JSON, {err}: {line}"));
    assert_eq!(reply["jsonrpc"], json!("2.0"), "{line}");
    assert_eq!(reply["id"], json!(id), "{line}");
    assert!(
        reply.get("result").is_some() != reply.get("error").is_some(),
        "{line}"
    );
    reply
}

fn saved_list(tools: &[&str]) -> Value {
    let tools: Vec<Value> = tools
        .iter()
        .map(|name| json!({ "name": name, "inputSchema": { "type": "object" } }))
        .collect();
    json!({ "tools": tools })
}

fn listed(reply: &Value) -> Vec<String> {
    reply["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("no tools in {reply}"))
        .iter()
        .map(|tool| tool["name"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn initialize_as_claude(agent: &mut Agent) {
    agent.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "claude-code", "version": "1.0" }
        }
    }));
}

/**
 * Starts a session through the bridge against `base` and checks that each reply is JSON-RPC with
 * the id it answers. `initialize` and `tools/list` must answer within `NO_WAIT` from the saved list
 **/
fn json_rpc_session(base: &str) -> (tempfile::TempDir, Agent) {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    Spool::new(state.clone()).save_tools(&saved_list(&["search", "remember"]));
    let mut agent = Agent::start_with(base, "no-token", dir.path(), &state);

    let start = Instant::now();
    initialize_as_claude(&mut agent);
    let reply = assert_answers(&agent.line(), 1);
    let took = start.elapsed();
    assert!(took < NO_WAIT, "initialize took {took:?}");
    assert_eq!(
        reply["result"]["capabilities"]["tools"]["listChanged"],
        json!(true),
        "{reply}"
    );
    agent.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    let start = Instant::now();
    agent.send(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }));
    let reply = assert_answers(&agent.line(), 2);
    let took = start.elapsed();
    assert!(took < NO_WAIT, "tools/list took {took:?}");
    assert!(listed(&reply).contains(&"search".to_string()), "{reply}");

    agent.send(&json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": { "name": "remember", "arguments": { "name": "stall", "body": "stallword\n" } }
    }));
    let reply = assert_answers(&agent.line(), 3);
    assert_queued(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default(),
    );
    (dir, agent)
}

/// A read, which a server that never answers holds for the bridge's whole timeout
fn search_answers(agent: &mut Agent) {
    agent.send(&json!({
        "jsonrpc": "2.0", "id": 4, "method": "tools/call",
        "params": { "name": "search", "arguments": { "query": "stallword" } }
    }));
    assert_answers(&agent.line(), 4);
}

/// Closes the input, and every line the bridge writes before it exits is a notification
fn ends_with_notifications_only(mut agent: Agent) {
    drop(agent.child.stdin.take());
    loop {
        match agent.lines.recv_timeout(REPLY_TIMEOUT) {
            Ok(line) => {
                let message: Value = serde_json::from_str(&line)
                    .unwrap_or_else(|err| panic!("not JSON, {err}: {line}"));
                assert_eq!(message["jsonrpc"], json!("2.0"), "{line}");
                assert!(
                    message["method"].is_string() && message.get("id").is_none(),
                    "{line}"
                );
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("the bridge did not exit"),
        }
    }
}

#[test]
fn a_server_that_accepts_and_never_answers_gets_a_local_initialize_in_time() {
    let stub = Stub::start(|_, _| Reply::Never);
    let (_dir, agent) = json_rpc_session(&stub.base);
    ends_with_notifications_only(agent);
}

#[test]
fn a_proxy_that_answers_an_html_502_never_reaches_stdout() {
    let stub = Stub::start(|_, _| Reply::After {
        delay: Duration::ZERO,
        status: 502,
        body: "<html><body>502 Bad Gateway</body></html>".into(),
        brain: false,
    });
    let (_dir, mut agent) = json_rpc_session(&stub.base);
    search_answers(&mut agent);
    ends_with_notifications_only(agent);
}

#[test]
fn a_2xx_body_that_is_not_json_rpc_never_reaches_stdout() {
    let stub = Stub::start(|_, _| Reply::After {
        delay: Duration::ZERO,
        status: 200,
        body: "{\"status\":\"ok\"}".into(),
        brain: false,
    });
    let (_dir, mut agent) = json_rpc_session(&stub.base);
    search_answers(&mut agent);
    ends_with_notifications_only(agent);
}

#[test]
fn a_late_tool_list_is_saved_and_the_client_hears_it_changed() {
    let stub = Stub::start(|method, _| {
        match method {
        "initialize" => Reply::After {
            delay: Duration::ZERO,
            status: 200,
            body: r#"{"jsonrpc":"2.0","id":ID,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"brain","version":"0"}}}"#.into(),
            brain: true,
        },
        // Past the bridge's deadline, so the client gets the saved list first
        "tools/list" => Reply::After {
            delay: NO_WAIT,
            status: 200,
            body: r#"{"jsonrpc":"2.0","id":ID,"result":{"tools":[{"name":"search","inputSchema":{"type":"object"}},{"name":"fresh","inputSchema":{"type":"object"}}]}}"#.into(),
            brain: true,
        },
        _ => Reply::Never,
    }
    });
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let spool = Spool::new(state.clone());
    spool.save_tools(&saved_list(&["search"]));
    let mut agent = Agent::start_with(&stub.base, "no-token", dir.path(), &state);

    initialize_as_claude(&mut agent);
    let reply = assert_answers(&agent.line(), 1);
    assert_eq!(
        reply["result"]["serverInfo"]["version"],
        json!("0"),
        "{reply}"
    );
    assert_eq!(
        reply["result"]["capabilities"]["tools"]["listChanged"],
        json!(true),
        "{reply}"
    );
    agent.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    agent.send(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }));
    let reply = assert_answers(&agent.line(), 2);
    assert!(!listed(&reply).contains(&"fresh".to_string()), "{reply}");

    let line = agent.line();
    let notice: Value = serde_json::from_str(&line).unwrap_or_else(|err| panic!("{err}: {line}"));
    assert_eq!(
        notice,
        json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" })
    );
    let saved = spool.tools().unwrap_or_default();
    assert_eq!(saved["tools"][1]["name"], json!("fresh"), "{saved}");

    // The server still answers late, and the saved list the client gets now has the fresh tool
    agent.send(&json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }));
    let reply = assert_answers(&agent.line(), 3);
    assert!(listed(&reply).contains(&"fresh".to_string()), "{reply}");
}

#[test]
fn a_bridge_on_a_stalled_server_exits_at_eof_and_hands_its_spool_to_brain_save() {
    let stub = Stub::start(|_, _| Reply::Never);
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    Spool::new(state.clone()).save_tools(&saved_list(&["search", "remember"]));
    let started = dir.path().join("started");
    let fake = dir.path().join("fake-brain");
    write(
        &fake,
        &format!("#!/bin/sh\necho \"$@\" >> '{}'\n", started.display()),
    );
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let mut agent = Agent::start_exe(&stub.base, "no-token", dir.path(), &state, &fake);

    initialize_as_claude(&mut agent);
    assert_answers(&agent.line(), 1);
    agent.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    agent.send(&json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": { "name": "remember", "arguments": { "name": "stall", "body": "stallword\n" } }
    }));
    assert_answers(&agent.line(), 2);

    // The posts to the stalled server are still open, and the exit must not wait on them
    ends_with_notifications_only(agent);
    eventually("the bridge never started brain save", || {
        fs::read_to_string(&started).is_ok_and(|text| text.lines().any(|line| line == "save"))
    });
}

/// As rmcp: no header means a version it knows, and a header it does not know is a 400
fn known_versions_only(method: &str, protocol: Option<&str>) -> Reply {
    if protocol
        .is_some_and(|version| !["2025-03-26", "2025-06-18", "2025-11-25"].contains(&version))
    {
        return Reply::After {
            delay: Duration::ZERO,
            status: 400,
            body: "Bad Request: Unsupported MCP-Protocol-Version".into(),
            brain: true,
        };
    }

    match method {
        // Past the bridge's deadline, so the client gets the local answer first
        "initialize" => Reply::After {
            delay: NO_WAIT,
            status: 200,
            body: r#"{"jsonrpc":"2.0","id":ID,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"brain","version":"0"}}}"#.into(),
            brain: true,
        },
        "tools/call" => Reply::After {
            delay: Duration::ZERO,
            status: 200,
            body: r#"{"jsonrpc":"2.0","id":ID,"result":{"content":[{"type":"text","text":"header HEADER"}],"isError":false}}"#.into(),
            brain: true,
        },
        _ => Reply::Never,
    }
}

/// Starts a session as a client that asks for a protocol version newer than the server knows
fn initialize_as_a_newer_client(agent: &mut Agent) {
    agent.send(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2099-01-01",
            "capabilities": {},
            "clientInfo": { "name": "claude-code", "version": "9.0" }
        }
    }));
    let reply = assert_answers(&agent.line(), 1);
    assert_eq!(
        reply["result"]["protocolVersion"],
        json!("2099-01-01"),
        "{reply}"
    );
    agent.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
}

/// The `mcp-protocol-version` header the stub saw on a search, `none` when there was none
fn header_of_a_search(agent: &mut Agent, id: i64) -> String {
    agent.send(&json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": { "name": "search", "arguments": { "query": "deploy" } }
    }));
    let reply = assert_answers(&agent.line(), id);
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("the search failed: {reply}"))
        .to_string()
}

#[test]
fn a_client_newer_than_the_server_keeps_its_tools_after_a_stalled_initialize() {
    let stub = Stub::start(known_versions_only);
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let spool = Spool::new(state.clone());
    spool.save_tools(&saved_list(&["search"]));
    let mut agent = Agent::start_with(&stub.base, "no-token", dir.path(), &state);

    // Before the server answers, the bridge names no version it does not know to be the server's
    initialize_as_a_newer_client(&mut agent);
    assert_eq!(header_of_a_search(&mut agent, 2), "header none");
    eventually(
        "the late initialize never saved the server's version",
        || spool.protocol().as_deref() == Some("2025-06-18"),
    );
    assert_eq!(header_of_a_search(&mut agent, 3), "header 2025-06-18");
    drop(agent);

    // The next session sends the saved version before the server answers
    let mut agent = Agent::start_with(&stub.base, "no-token", dir.path(), &state);
    initialize_as_a_newer_client(&mut agent);
    assert_eq!(header_of_a_search(&mut agent, 2), "header 2025-06-18");
}

#[test]
fn a_discover_probe_never_holds_the_initialize_behind_it_on_a_stalled_server() {
    let stub = Stub::start(|_, _| Reply::Never);
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    Spool::new(state.clone()).save_tools(&saved_list(&["search"]));
    let mut agent = Agent::start_with(&stub.base, "no-token", dir.path(), &state);

    // Claude Code and Codex probe `server/discover` first, and send `initialize` once it fails
    let start = Instant::now();
    agent.send(&json!({
        "jsonrpc": "2.0", "id": "server-discover-probe-1", "method": "server/discover",
        "params": { "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" } }
    }));
    let line = agent.line();
    let took = start.elapsed();
    assert!(took < NO_WAIT, "discover took {took:?}");
    let reply: Value = serde_json::from_str(&line).unwrap_or_else(|err| panic!("{err}: {line}"));
    assert_eq!(reply["id"], json!("server-discover-probe-1"), "{line}");
    assert_eq!(reply["error"]["code"], json!(-32601), "{line}");

    let start = Instant::now();
    initialize_as_claude(&mut agent);
    assert_answers(&agent.line(), 1);
    let took = start.elapsed();
    assert!(took < NO_WAIT, "initialize took {took:?}");
}

#[test]
fn a_second_initialize_names_no_protocol_version_its_body_could_contradict() {
    let stub = Stub::start(|method, _| {
        match method {
        "initialize" => Reply::After {
            delay: Duration::ZERO,
            status: 200,
            body: r#"{"jsonrpc":"2.0","id":ID,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"header HEADER","version":"0"}}}"#.into(),
            brain: true,
        },
        _ => Reply::Never,
    }
    });
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let mut agent = Agent::start_with(&stub.base, "no-token", dir.path(), &state);
    initialize_as_claude(&mut agent);
    let reply = assert_answers(&agent.line(), 1);
    assert_eq!(reply["result"]["serverInfo"]["name"], json!("header none"));

    // rmcp refuses an `initialize` whose header and body name different versions
    agent.send(&json!({
        "jsonrpc": "2.0", "id": 2, "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "claude-code", "version": "1.0" }
        }
    }));
    let reply = assert_answers(&agent.line(), 2);
    assert_eq!(
        reply["result"]["serverInfo"]["name"],
        json!("header none"),
        "{reply}"
    );
}

#[test]
fn a_client_older_than_the_saved_version_keeps_its_own_after_a_stalled_initialize() {
    let stub = Stub::start(|method, protocol| match method {
        "tools/call" => known_versions_only(method, protocol),
        _ => Reply::Never,
    });
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let spool = Spool::new(state.clone());
    spool.save_tools(&saved_list(&["search"]));
    // Saved by a session of a newer client, which the server answered with a newer version
    spool.save_protocol("2025-11-25");
    let mut agent = Agent::start_with(&stub.base, "no-token", dir.path(), &state);
    initialize_as_claude(&mut agent);
    assert_answers(&agent.line(), 1);
    assert_eq!(header_of_a_search(&mut agent, 2), "header 2025-06-18");
}

#[test]
fn a_rolled_back_server_takes_a_write_spooled_with_a_version_it_no_longer_knows() {
    let stub = Stub::start(known_versions_only);
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(REPLY_TIMEOUT))
        .build()
        .into();
    // Spooled under a newer release, which chose a version the release now serving never knew
    let write = SpooledWrite {
        path: "mcp".into(),
        protocol: Some("2099-01-01".into()),
        body: json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "remember", "arguments": { "name": "n", "body": "b\n" } }
        }),
    };
    let body = send(&agent, &stub.base, "no-token", &write)
        .unwrap_or_else(|err| panic!("the write was refused for its header: {err:#}"));
    assert!(body.contains("header none"), "{body}");
}

#[test]
fn a_discover_sent_as_a_notification_gets_no_reply() {
    let stub = Stub::start(|_, _| Reply::Never);
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    Spool::new(state.clone()).save_tools(&saved_list(&["search"]));
    let mut agent = Agent::start_with(&stub.base, "no-token", dir.path(), &state);
    agent.send(&json!({ "jsonrpc": "2.0", "method": "server/discover", "params": {} }));
    initialize_as_claude(&mut agent);
    assert_answers(&agent.line(), 1);
}
