//! What brain must survive in production: a kill mid-write, a second process beside the server,
//! and a corrupt index

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use std::{env, fs, panic};

use brain::config::Config;
use brain::store::db::Writer;
use brain::{
    config,
    ml::embed,
    serve::{http, token},
    store::sqlite,
    upkeep::ingest,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const WAIT: Duration = Duration::from_secs(20);
/// How long one CLI command may run before the test kills it and fails
const CLI_WAIT: Duration = Duration::from_secs(60);
/// The wait for a command that is meant to never end, so the test does not spend `CLI_WAIT`
const SHORT_WAIT: Duration = Duration::from_secs(3);
/// A full rebuild on a loaded host, still inside the CI test budget
const REBUILD_WAIT: Duration = Duration::from_secs(120);

struct Tree {
    _dir: tempfile::TempDir,
    root: PathBuf,
    config_path: PathBuf,
    config: Config,
    acl: PathBuf,
}

impl Tree {
    fn new(notes: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let vault = root.join("vault");
        let data = root.join("data");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        let config_path = root.join("brain.toml");
        fs::write(
            &config_path,
            format!(
                r#"vault = "{vault}"
data_dir = "{data}"

[[sources]]
name = "vault"
path = "{vault}"
glob = "**/*.md"
scope = "global"
read_only = false

[nightly]
decay = "off"
consolidate = "off"
"#,
                vault = vault.display(),
                data = data.display(),
            ),
        )
        .unwrap();
        let acl = root.join("acl.toml");
        fs::write(
            &acl,
            "[client.agent]\ngrants = [{ scope = \"*\", perm = \"admin\" }]\n\n[client.laptop]\ngrants = [{ scope = \"global\", perm = \"read\" }]\n",
        )
        .unwrap();
        let config = config::load(&config_path).unwrap();
        let tree = Self {
            _dir: dir,
            root,
            config_path,
            config,
            acl,
        };
        for i in 0..notes {
            tree.note(&format!("notes/n{i}.md"), &format!("seedword{i}"));
        }
        tree
    }

    fn note(&self, rel: &str, word: &str) {
        let path = self.config.vault.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            format!("---\ntitle: {word}\n---\n\n{word} and some padding text\n"),
        )
        .unwrap();
    }

    /// The CLI with no server URL, no saved credentials and this tree's config. A command that
    /// runs past `CLI_WAIT` is killed, and the test fails naming it
    fn brain(&self, args: &[&str]) -> Output {
        self.brain_within(args, CLI_WAIT)
    }

    fn brain_within(&self, args: &[&str], wait: Duration) -> Output {
        self.brain_env(args, &[], wait)
    }

    /// `brain_within` with `env` set on top
    fn brain_env(&self, args: &[&str], env: &[(&str, &str)], wait: Duration) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_brain"))
            .arg("--config")
            .arg(&self.config_path)
            .args(args)
            .current_dir(&self.root)
            .env_remove("BRAIN_URL")
            .env_remove("BRAIN_TOKEN")
            .env_remove("XDG_CONFIG_HOME")
            .env("HOME", self.root.join("home"))
            // The model fetch of an ingest meets a closed proxy port and gives up at once, where it
            // would download 326 MB. Loopback stays direct
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("https_proxy", "http://127.0.0.1:9")
            .env("ALL_PROXY", "http://127.0.0.1:9")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = read_all(child.stdout.take().unwrap());
        let stderr = read_all(child.stderr.take().unwrap());
        let deadline = Instant::now() + wait;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }

            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("brain {} ran past {wait:?}", args.join(" "));
            }

            thread::sleep(Duration::from_millis(20));
        };
        // A detached child that kept the pipe open must not hold the test either
        let left = deadline.saturating_duration_since(Instant::now()) + Duration::from_secs(1);
        Output {
            status,
            stdout: stdout.recv_timeout(left).unwrap_or_default(),
            stderr: stderr.recv_timeout(left).unwrap_or_default(),
        }
    }

    fn dbs(&self) -> [PathBuf; 2] {
        [self.config.index_db(), self.config.personal_db()]
    }

    /// Every markdown file in the vault, with the one word that names it
    fn notes_on_disk(&self) -> Vec<(PathBuf, String)> {
        let mut out = Vec::new();
        let mut dirs = vec![self.config.vault.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }

                if path.extension().is_none_or(|ext| ext != "md") {
                    continue;
                }

                let text = fs::read_to_string(&path).unwrap();
                if let Some(word) = text
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .find(|word| word.starts_with("seedword") || word.starts_with("crashword"))
                {
                    out.push((path, word.to_string()));
                }
            }
        }
        out
    }
}

/// Reads a pipe to its end on a thread, so a full pipe never stalls the child
fn read_all(mut pipe: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        let _ = tx.send(bytes);
    });
    rx
}

#[test]
fn a_cli_command_that_never_ends_fails_the_test_with_its_args() {
    let tree = Tree::new(0);
    let started = Instant::now();
    // `serve` runs until a signal, the shape of a command that hangs on a lock
    let args = ["serve", "--listen", "127.0.0.1:0"];
    let panic = panic::catch_unwind(AssertUnwindSafe(|| tree.brain_within(&args, SHORT_WAIT)))
        .expect_err("brain serve ended on its own");
    let message = panic.downcast_ref::<String>().cloned().unwrap_or_default();
    assert!(message.contains(&args.join(" ")), "{message}");
    assert!(
        started.elapsed() < SHORT_WAIT + Duration::from_secs(5),
        "{message}"
    );
}

/// What `PRAGMA integrity_check` and the FTS5 checks find wrong. Empty means whole
fn integrity(path: &Path) -> Vec<String> {
    let conn = rusqlite::Connection::open(path).unwrap();
    let mut problems = Vec::new();
    let rows: rusqlite::Result<Vec<String>> = conn
        .prepare("PRAGMA integrity_check")
        .and_then(|mut stmt| stmt.query_map([], |row| row.get(0))?.collect());
    match rows {
        Ok(rows) if rows == ["ok"] => {}
        Ok(rows) => problems.extend(rows),
        Err(err) => problems.push(err.to_string()),
    }

    // quick_check reads `ok` on an index whose FTS tables disagree with `chunks`, which is error 267
    for table in ["chunks_fts", "chunks_tri", "session_fts"] {
        let check = format!("INSERT INTO {table} ({table}) VALUES ('integrity-check')");
        if let Err(err) = conn.execute(&check, []) {
            problems.push(format!("{table}: {err}"));
        }
    }
    problems
}

fn assert_whole(tree: &Tree, when: &str) {
    for db in tree.dbs() {
        let problems = integrity(&db);
        assert!(
            problems.is_empty(),
            "{when}: {}: {problems:?}",
            db.display()
        );
    }
}

fn http() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .into()
}

fn get(base: &str, token: &str, path: &str) -> (u16, String) {
    match http()
        .get(format!("{base}{path}"))
        .header("authorization", &format!("Bearer {token}"))
        .call()
    {
        Ok(mut response) => (
            response.status().as_u16(),
            response.body_mut().read_to_string().unwrap_or_default(),
        ),
        Err(err) => (0, err.to_string()),
    }
}

fn post(base: &str, token: &str, path: &str, body: &Value) -> (u16, String) {
    match http()
        .post(format!("{base}{path}"))
        .header("authorization", &format!("Bearer {token}"))
        .send_json(body)
    {
        Ok(mut response) => (
            response.status().as_u16(),
            response.body_mut().read_to_string().unwrap_or_default(),
        ),
        Err(err) => (0, err.to_string()),
    }
}

fn health(base: &str) -> Value {
    let (status, body) = get(base, "", "/health");
    assert_eq!(status, 200, "{body}");
    serde_json::from_str(&body).unwrap()
}

fn search_paths(base: &str, token: &str, word: &str) -> Vec<String> {
    let (status, body) = get(base, token, &format!("/api/search?q={word}&status=any"));
    assert_eq!(status, 200, "{word}: {body}");
    let result: Value = serde_json::from_str(&body).unwrap();
    result["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["path"].as_str().unwrap_or_default().to_string())
        .collect()
}

/// Sets a flag on drop, also on a panic, so a helper thread stops with the test
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// A seeded xorshift, so a failing kill point reruns the same way
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

// Crash safety

const CHILD_CONFIG: &str = "BRAIN_TEST_CRASH_CONFIG";
/// Set to run the child server with no embedder
const CHILD_PLAIN: &str = "BRAIN_TEST_CRASH_PLAIN";
/// Set to run the child server with an embedder that ignores stop
const CHILD_STUCK: &str = "BRAIN_TEST_CRASH_STUCK";
const CRASH_RUNS: u64 = 20;
const CRASH_SEED: u64 = 0x169;

/// Embeds slowly, so a kill often lands while a batch is out
struct SlowEmbedder;

impl embed::Embedder for SlowEmbedder {
    fn model_name(&self) -> &'static str {
        "crash-test"
    }

    fn dim(&self) -> i32 {
        8
    }

    fn embed(&mut self, texts: &[String]) -> anyhow::Result<Vec<Vec<i8>>> {
        thread::sleep(Duration::from_millis(15));
        // Texts that share a prefix must not share a vector, or MMR drops one as a duplicate
        Ok(texts
            .iter()
            .map(|text| {
                Sha256::digest(text.as_bytes())[..8]
                    .iter()
                    .map(|b| i8::try_from(b % 100).unwrap_or(1) - 50)
                    .collect()
            })
            .collect())
    }
}

/// True while `StuckEmbedder` is inside `embed`
static IN_EMBED: AtomicBool = AtomicBool::new(false);

/// Stands for the ONNX Runtime and CUDA static destructors, which abort under a live thread
extern "C" fn abort_while_embedding() {
    if IN_EMBED.load(Ordering::SeqCst) {
        // SAFETY: `abort` has no preconditions
        unsafe { libc::abort() }
    }
}

/// Blocks far past the shutdown wait, as a long CUDA embed group does
struct StuckEmbedder;

impl embed::Embedder for StuckEmbedder {
    fn model_name(&self) -> &'static str {
        "stuck-test"
    }

    fn dim(&self) -> i32 {
        8
    }

    fn embed(&mut self, _texts: &[String]) -> anyhow::Result<Vec<Vec<i8>>> {
        IN_EMBED.store(true, Ordering::SeqCst);
        eprintln!("embed started");
        thread::sleep(Duration::from_secs(30));
        IN_EMBED.store(false, Ordering::SeqCst);
        anyhow::bail!("unreachable in a passing test")
    }
}

/**
 * The server the crash test kills. It runs `brain::serve::http::serve`, the call behind `brain serve`,
 * in a copy of this test binary. The real binary would load `EmbeddingGemma`, which a test cannot
 * download, so this one embeds with `SlowEmbedder`. Run alone, it does nothing
 **/
#[test]
fn crash_child() {
    let Some(config_path) = env::var_os(CHILD_CONFIG) else {
        return;
    };
    let config_path = PathBuf::from(config_path);
    let config = config::load(&config_path).unwrap();
    let embedder: Option<Box<dyn embed::Embedder>> = if env::var_os(CHILD_PLAIN).is_some() {
        None
    } else if env::var_os(CHILD_STUCK).is_some() {
        // SAFETY: the handler is an `extern "C"` function with no arguments
        unsafe { libc::atexit(abort_while_embedding) };
        Some(Box::new(StuckEmbedder))
    } else {
        Some(Box::new(SlowEmbedder))
    };
    let writer = Writer::spawn_configured(&config, embedder, None, None).unwrap();
    let acl = config_path.with_file_name("acl.toml");
    http::serve(config, writer, &acl, "127.0.0.1:0".parse().unwrap()).unwrap();
}

struct Server {
    child: Child,
    base: String,
    stderr: mpsc::Receiver<String>,
}

/// The child server's embedder
#[derive(Clone, Copy, PartialEq, Eq)]
enum Embedder {
    Slow,
    None,
    Stuck,
}

impl Server {
    fn start(tree: &Tree) -> Self {
        Self::start_with(tree, Embedder::Slow)
    }

    fn start_with(tree: &Tree, embedder: Embedder) -> Self {
        let mut command = Command::new(env::current_exe().unwrap());
        if embedder == Embedder::None {
            command.env(CHILD_PLAIN, "1");
        }
        if embedder == Embedder::Stuck {
            command.env(CHILD_STUCK, "1");
        }
        let mut child = command
            .args([
                "crash_child",
                "--exact",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env(CHILD_CONFIG, &tree.config_path)
            .current_dir(&tree.root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    return;
                }
            }
        });
        let deadline = Instant::now() + WAIT;
        let mut seen = Vec::new();
        let base = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if let Ok(line) = rx.recv_timeout(left) {
                if let Some(base) = line.strip_prefix("listening on ") {
                    break base.to_string();
                }
                seen.push(line);
            } else {
                let _ = child.kill();
                panic!("the server did not start: {seen:?}");
            }
        };
        Self {
            child,
            base,
            stderr: rx,
        }
    }

    /// Waits for the first ingest to end, and returns what the server printed meanwhile
    fn wait_indexed(&self) -> Vec<String> {
        let deadline = Instant::now() + WAIT;
        while health(&self.base)["indexing"] != false {
            assert!(Instant::now() < deadline, "the first ingest never ended");
            thread::sleep(Duration::from_millis(20));
        }
        self.stderr.try_iter().collect()
    }

    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    /// Sends SIGTERM, as `docker stop` does, and returns how long the server took to exit
    fn terminate(&mut self, wait: Duration) -> Option<Duration> {
        let sent = Instant::now();
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success(), "kill -TERM");
        while sent.elapsed() < wait {
            if self.child.try_wait().unwrap().is_some() {
                return Some(sent.elapsed());
            }

            thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Writes notes, remembers and sessions until told to stop, ignoring the errors of a dead server
fn feed(tree_vault: &Path, base: &str, token: &str, run: u64, stop: &AtomicBool) {
    let mut i = 0;
    while !stop.load(Ordering::SeqCst) && i < 200 {
        let word = format!("crashword{run}x{i}");
        match i % 3 {
            0 => {
                let path = tree_vault.join(format!("fed/{word}.md"));
                let _ = fs::create_dir_all(path.parent().unwrap());
                let _ = fs::write(
                    &path,
                    format!("---\ntitle: {word}\n---\n\n{word} written to disk\n"),
                );
            }
            1 => {
                post(
                    base,
                    token,
                    "/api/remember",
                    &json!({
                        "name": word, "body": format!("{word} remembered\n"), "scope": "global",
                        "agent": "crash", "session": "s", "idempotency_key": word,
                    }),
                );
            }
            _ => {
                post(
                    base,
                    token,
                    "/api/sessions",
                    &json!({
                        "agent": "claude", "id": word, "hash": word, "mtime": i,
                        "text": format!("a session about {word}\n"),
                        "started": "2026-10-31T00:00:00Z",
                    }),
                );
            }
        }
        i += 1;
    }
}

#[test]
fn a_server_killed_at_any_point_restarts_on_a_whole_index() {
    let tree = Tree::new(30);
    ingest::run(&tree.config).unwrap();
    let token = token::add(&tree.config, "agent").unwrap();
    let mut rng = Rng(CRASH_SEED);
    for run in 0..CRASH_RUNS {
        let server = Server::start(&tree);
        let printed = server.wait_indexed();
        let ingest = &health(&server.base)["jobs"]["ingest"];
        assert!(
            ingest["last_error"].is_null(),
            "run {run}, seed {CRASH_SEED}: {ingest} {printed:?}"
        );
        let stop = Arc::new(AtomicBool::new(false));
        let _guard = StopOnDrop(Arc::clone(&stop));
        let feeder = {
            let (vault, base, token) = (
                tree.config.vault.clone(),
                server.base.clone(),
                token.clone(),
            );
            let stop = Arc::clone(&stop);
            thread::spawn(move || feed(&vault, &base, &token, run, &stop))
        };
        thread::sleep(Duration::from_millis(rng.below(400)));
        server.kill();
        stop.store(true, Ordering::SeqCst);
        feeder.join().unwrap();
        assert_whole(&tree, &format!("run {run}, seed {CRASH_SEED}"));
    }

    let server = Server::start(&tree);
    let printed = server.wait_indexed();
    let report = health(&server.base);
    assert!(
        report["jobs"]["ingest"]["last_error"].is_null(),
        "{report} {printed:?}"
    );
    let notes = tree.notes_on_disk();
    assert!(notes.len() > 30, "{}", notes.len());
    for (path, word) in notes {
        let rel = path.strip_prefix(&tree.root).unwrap().display().to_string();
        let hits = search_paths(&server.base, &token, &word);
        let indexed: i64 = rusqlite::Connection::open(tree.config.index_db())
            .unwrap()
            .query_row("SELECT COUNT(*) FROM docs WHERE path = ?1", [&rel], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(
            hits.contains(&rel),
            "{rel} is not searchable ({indexed} rows): {hits:?}"
        );
    }
    server.kill();
    assert_whole(&tree, "after the last run");
}

// One writer

#[test]
fn a_cli_command_beside_the_server_opens_no_second_writer() {
    let mut tree = Tree::new(10);
    fs::write(
        tree.config.vault.join("notes/linker.md"),
        "---\ntitle: linker\n---\n\nlinkerword points at [[n3]]\n",
    )
    .unwrap();
    ingest::run(&tree.config).unwrap();
    // A source the owner unmounted after it was indexed, which forget-source deletes through the server
    let gone = tree.root.join("gone");
    fs::create_dir_all(&gone).unwrap();
    fs::write(gone.join("g.md"), "goneword in a dropped source\n").unwrap();
    let mut config = fs::read_to_string(&tree.config_path).unwrap();
    let _ = write!(
        config,
        "\n[[sources]]\nname = \"gone\"\npath = \"{}\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = true\n",
        gone.display()
    );
    fs::write(&tree.config_path, config).unwrap();
    tree.config = config::load(&tree.config_path).unwrap();
    ingest::run(&tree.config).unwrap();
    fs::rename(&gone, tree.root.join("moved")).unwrap();
    // A note that lost its link rows, which relink writes back through the server
    let dropped = rusqlite::Connection::open(tree.config.index_db())
        .unwrap()
        .execute("DELETE FROM links", [])
        .unwrap();
    assert_eq!(dropped, 1);
    let token = token::add(&tree.config, "agent").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = http::spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();

    // The server keeps writing while every command runs
    let stop = Arc::new(AtomicBool::new(false));
    let _guard = StopOnDrop(Arc::clone(&stop));
    let writes = {
        let (base, token, stop) = (base.clone(), token.clone(), Arc::clone(&stop));
        thread::spawn(move || {
            let mut i = 0;
            while !stop.load(Ordering::SeqCst) && i < 500 {
                let word = format!("crashword{i}");
                let (status, body) = post(
                    &base,
                    &token,
                    "/api/remember",
                    &json!({
                        "name": word, "body": format!("{word} beside the CLI\n"), "scope": "global",
                        "agent": "w", "session": "s", "idempotency_key": word,
                    }),
                );
                assert_eq!(status, 200, "{body}");
                i += 1;
            }
            i
        })
    };

    // Maintenance goes through the server, and a full ingest or a rebuild refuses the lock
    fs::write(
        tree.root.join("eval.toml"),
        "[[queries]]\nquery = \"seedword3\"\nexpect = [\"vault/notes/n3.md\"]\n",
    )
    .unwrap();
    let commands: [&[&str]; 9] = [
        &["decay", "--dry-run"],
        &["consolidate", "--dry-run"],
        &["lint"],
        &["restore", "index:1"],
        &["eval", "--file", "eval.toml"],
        &["forget-source", "gone"],
        &["relink"],
        &["ingest"],
        &["reindex"],
    ];
    let outputs: Vec<_> = thread::scope(|scope| {
        let handles: Vec<_> = commands
            .iter()
            .map(|args| scope.spawn(|| (args[0], args.join(" "), tree.brain(args))))
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for (command, args, out) in outputs {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        match command {
            "ingest" | "reindex" => {
                assert!(!out.status.success(), "brain {args} ran beside the server");
                assert!(
                    stderr.contains("holds the writer lock"),
                    "brain {args}: {stderr}"
                );
            }
            "restore" => {
                // index:1 is active, so the server answers with it as it is
                assert!(out.status.success(), "brain {args}: {stderr}");
                assert!(
                    stdout.contains("\"id\": \"index:1\""),
                    "brain {args}: {stdout}"
                );
            }
            "eval" => {
                assert!(out.status.success(), "brain {args}: {stderr}");
                assert!(
                    stdout.contains(": 1 queries  recall@10 1.000"),
                    "brain {args}: {stdout}"
                );
            }
            "forget-source" => {
                assert!(out.status.success(), "brain {args}: {stderr}");
                assert!(
                    stdout.contains("forget-source gone: deleted 1"),
                    "brain {args}: {stdout}"
                );
            }
            "relink" => {
                assert!(out.status.success(), "brain {args}: {stderr}");
                assert!(
                    stdout.contains("wrote 1 links, 1 resolved\n  vault: read"),
                    "brain {args}: {stdout}"
                );
            }
            _ => {
                assert!(out.status.success(), "brain {args}: {stderr}");
                assert!(stdout.starts_with(command), "brain {args}: {stdout}");
                if command == "decay" {
                    assert!(
                        stdout.contains("0 moves, no report"),
                        "brain {args}: {stdout}"
                    );
                }
            }
        }
    }

    // A search beside the server reads, and the deploy check passes --reader to say so
    for args in [
        &["search", "seedword3", "--json"][..],
        &["search", "seedword3", "--json", "--reader"],
    ] {
        let out = tree.brain(args);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(stdout.contains("vault/notes/n3.md"), "{args:?}: {stdout}");
    }
    // A local session start beside the server reads too
    let out = tree.brain(&["context", "--project", "infra"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The first token of a fresh install is added beside the running server
    let out = tree.brain(&["token", "add", "laptop"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let laptop = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert_eq!(get(&base, &laptop, "/api/search?q=seedword3").0, 200);
    // Maintenance needs an owner token
    let (status, body) = post(
        &base,
        &laptop,
        "/api/admin/decay",
        &json!({ "dry_run": true, "today": 0 }),
    );
    assert_eq!(status, 403, "{body}");

    stop.store(true, Ordering::SeqCst);
    let written = writes.join().unwrap();
    assert!(written > 0);
    let (status, _) = get(&base, &token, "/api/search?q=crashword0");
    assert_eq!(status, 200);
    drop(server);
    assert_whole(&tree, "after the CLI ran beside the server");
    let index = rusqlite::Connection::open(tree.config.index_db()).unwrap();
    let docs: i64 = index
        .query_row("SELECT COUNT(*) FROM docs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        docs,
        11 + written,
        "the reindex beside the server dropped notes"
    );
    let links: i64 = index
        .query_row(
            "SELECT COUNT(*) FROM links WHERE dst LIKE 'index:%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(links, 1, "relink beside the server wrote no link");
}

/// The stop production saw: `docker stop` during a nightly job waited, then killed mid-commit
#[test]
fn a_server_stopped_mid_consolidate_exits_at_once_on_a_whole_index() {
    let tree = Tree::new(0);
    // Every pair of rules is compared, so these keep consolidate busy for seconds
    for i in 0..400 {
        let words: Vec<String> = (0..60).map(|j| format!("r{i}w{j}")).collect();
        let path = tree.config.vault.join(format!("global/rule{i}.md"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            format!(
                "---\nname: rule{i}\ntype: feedback\nscope: global\nstatus: active\n---\n\nseedword{i} {}\n",
                words.join(" ")
            ),
        )
        .unwrap();
    }
    ingest::run(&tree.config).unwrap();
    let token = token::add(&tree.config, "agent").unwrap();
    let mut server = Server::start_with(&tree, Embedder::None);
    server.wait_indexed();

    let (done_tx, done_rx) = mpsc::channel();
    {
        let (base, token) = (server.base.clone(), token);
        thread::spawn(move || {
            let body = json!({ "dry_run": false, "today": 20_000 });
            let _ = done_tx.send(post(&base, &token, "/api/admin/consolidate", &body));
        });
    }
    thread::sleep(Duration::from_secs(1));
    assert!(
        done_rx.try_recv().is_err(),
        "consolidate ended before the stop, so give it more rules"
    );

    let took = server.terminate(Duration::from_secs(30));
    assert!(
        took.is_some_and(|took| took < Duration::from_secs(5)),
        "the server took {took:?} to stop"
    );
    let answer = done_rx.recv_timeout(Duration::from_secs(5));
    assert!(
        answer.as_ref().is_ok_and(|(status, _)| *status != 200),
        "{answer:?}"
    );
    assert_whole(&tree, "after a stop mid-consolidate");
}

/// A writer stuck in an embed call must not make the exit run static destructors, which aborted
#[test]
fn a_writer_that_ignores_stop_still_exits_with_status_zero() {
    let tree = Tree::new(3);
    let mut server = Server::start_with(&tree, Embedder::Stuck);
    // The first ingest sends the embed batch that blocks the writer
    loop {
        let line = server
            .stderr
            .recv_timeout(WAIT)
            .expect("the embed never started");
        if line == "embed started" {
            break;
        }
    }

    let took = server.terminate(Duration::from_secs(30));
    assert!(
        took.is_some_and(|took| took < Duration::from_secs(5)),
        "the server took {took:?} to stop"
    );
    let status = server.child.try_wait().unwrap().expect("exited");
    assert_eq!(status.code(), Some(0), "{status:?}");
}

/// `BRAIN_URL` may name the production server, and a stale `server.json` a dead one
#[test]
fn maintenance_beside_another_lock_holder_refuses_and_never_goes_remote() {
    let tree = Tree::new(3);
    ingest::run(&tree.config).unwrap();
    // A local ingest holds the writer lock
    let _lock = sqlite::lock_writer(&tree.config.index_db()).unwrap();
    let remote = TcpListener::bind("127.0.0.1:0").unwrap();
    remote.set_nonblocking(true).unwrap();
    let url = format!("http://{}", remote.local_addr().unwrap());
    let dead = {
        let port = TcpListener::bind("127.0.0.1:0").unwrap();
        port.local_addr().unwrap()
    };
    fs::write(
        tree.config.data_dir.join("server.json"),
        json!({ "url": format!("http://{dead}"), "token": "left-by-a-killed-server" }).to_string(),
    )
    .unwrap();

    let env = [("BRAIN_URL", url.as_str()), ("BRAIN_TOKEN", "remote-owner")];
    for args in [&["consolidate"][..], &["decay"], &["lint"]] {
        let out = tree.brain_env(args, &env, CLI_WAIT);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "brain {args:?} ran");
        assert!(
            stderr.contains("holds the writer lock"),
            "brain {args:?}: {stderr}"
        );
    }
    assert!(
        remote.accept().is_err(),
        "a maintenance command called BRAIN_URL"
    );
}

/// A server.json that names a service answering 404 on `/api/whoami` is not the server holding the lock
#[test]
fn maintenance_reports_the_busy_writer_when_whoami_answers_404() {
    let tree = Tree::new(3);
    ingest::run(&tree.config).unwrap();
    let _lock = sqlite::lock_writer(&tree.config.index_db()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    fs::write(
        tree.config.data_dir.join("server.json"),
        json!({ "url": url, "token": "t" }).to_string(),
    )
    .unwrap();
    // Answers 404 to every request until the test ends, and counts them
    let asked = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let _guard = StopOnDrop(Arc::clone(&stop));
    listener.set_nonblocking(true).unwrap();
    let answer = {
        let (asked, stop) = (Arc::clone(&asked), Arc::clone(&stop));
        thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(SHORT_WAIT)).unwrap();
                let _ = stream.read(&mut [0u8; 2048]);
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
                asked.fetch_add(1, Ordering::SeqCst);
            }
        })
    };
    let out = tree.brain_env(&["decay"], &[], CLI_WAIT);
    stop.store(true, Ordering::SeqCst);
    answer.join().unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "brain decay ran");
    assert!(stderr.contains("holds the writer lock"), "{stderr}");
    assert!(!stderr.contains("running on the server"), "{stderr}");
    assert_eq!(
        asked.load(Ordering::SeqCst),
        1,
        "the CLI never asked whoami"
    );
}

// Ingest errors

/// Overwrites the root page of the FTS5 data table with garbage, the shape of the 2026-10-31 error
fn corrupt_fts(index: &Path) {
    let (page_size, root): (i64, i64) = {
        let conn = rusqlite::Connection::open(index).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        let page_size = conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .unwrap();
        let root = conn
            .query_row(
                "SELECT rootpage FROM sqlite_master WHERE name = 'chunks_fts_data'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        (page_size, root)
    };
    let mut bytes = fs::read(index).unwrap();
    let start = usize::try_from((root - 1) * page_size).unwrap();
    for byte in &mut bytes[start..start + usize::try_from(page_size).unwrap()] {
        *byte = 0xA5;
    }
    fs::write(index, bytes).unwrap();
}

#[test]
fn a_corrupt_index_fails_ingest_loudly_keeps_reads_and_reindex_rebuilds_it() {
    let tree = Tree::new(12);
    ingest::run(&tree.config).unwrap();
    let token = token::add(&tree.config, "agent").unwrap();
    corrupt_fts(&tree.config.index_db());
    assert_ne!(integrity(&tree.config.index_db()), Vec::<String>::new());

    // A changed note makes ingest delete its old FTS rows, which reads the corrupt page
    tree.note("notes/n0.md", "seedword0 changed");
    let writer = Writer::open(&tree.config).unwrap();
    assert!(ingest::ingest(&tree.config, &writer).is_err());
    let server = http::spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();
    let report = health(&base);
    assert_eq!(report["status"], "degraded", "{report}");
    let message = report["jobs"]["ingest"]["last_error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(message.starts_with("index corrupt"), "{report}");

    // Reads that need no FTS still answer, and a search fails instead of finding nothing
    let id = rusqlite::Connection::open(tree.config.index_db())
        .unwrap()
        .query_row(
            "SELECT id FROM docs WHERE path = 'vault/notes/n5.md'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    let (status, body) = get(&base, &token, &format!("/api/docs/index:{id}"));
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("seedword5"), "{body}");
    let (status, body) = get(&base, &token, "/api/search?q=seedword5");
    assert!(
        status >= 500 || body.contains("vault/notes/n5.md"),
        "{status} {body}"
    );
    drop(server);

    let out = tree.brain_within(&["reindex"], REBUILD_WAIT);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_whole(&tree, "after the reindex");
    // The token table is DB-only, so the reindex dropped it and the owner adds it again
    let token = token::add(&tree.config, "agent").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = http::spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    for (path, word) in tree.notes_on_disk() {
        let rel = path.strip_prefix(&tree.root).unwrap().display().to_string();
        let hits = search_paths(&server.base(), &token, &word);
        assert!(hits.contains(&rel), "{rel} lost in the reindex: {hits:?}");
    }
}

#[test]
fn brain_ingest_with_a_missing_source_prints_its_stats_and_exits_0() {
    let tree = Tree::new(3);
    let mut config = fs::read_to_string(&tree.config_path).unwrap();
    let _ = write!(
        config,
        "\n[[sources]]\nname = \"gone\"\npath = \"{}\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = true\n",
        tree.root.join("gone").display()
    );
    fs::write(&tree.config_path, config).unwrap();
    let out = tree.brain(&["ingest"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}{stderr}");
    assert!(stdout.starts_with("ingest"), "{stdout}");
    assert!(stderr.contains("gone"), "{stderr}");
}
