use std::fmt::Write as _;
use std::io::{ErrorKind, Read, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use brain::testing::{BLOCKED, NO_WAIT};
use rusqlite::Connection;

/// How long a hook may wait for its map in a test that reads the map, far past any load
const MAP_WAIT: &str = "60000";
/// How long a test waits for a hook to exit before it kills it and fails
const RUN_WAIT: Duration = Duration::from_secs(120);

/// Kills the fake indexer or git named by a pid file when the test ends, also on a panic
struct Reap(PathBuf);

impl Drop for Reap {
    fn drop(&mut self) {
        if let Ok(pid) = fs::read_to_string(&self.0) {
            let _ = Command::new("kill").arg(pid.trim()).status();
        }
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn script(path: &Path, text: &str) {
    write(path, text);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A committed repo of `n` Rust files, each with a few functions that call `shared`
fn repo(root: &Path, n: usize) -> PathBuf {
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    for i in 0..n {
        let mut text = String::new();
        for j in 0..6 {
            let _ = writeln!(
                text,
                "pub fn handler_{i}_{j}(value: u32) -> u32 {{\n    shared(value + {j})\n}}"
            );
        }
        write(&repo.join(format!("src/m{i}.rs")), &text);
    }
    write(
        &repo.join("src/shared.rs"),
        "pub fn shared(x: u32) -> u32 {\n    x\n}\n",
    );
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    repo
}

/**
 * `brain context --hook --cwd <repo>` with no server and no config, state under `root`. The hook
 * waits `MAP_WAIT` for the map, so a loaded machine still gets it. A test of the hook's own limit
 * sets `BRAIN_MAP_WAIT_MS` back in `extra`
 **/
fn hook_command(root: &Path, repo: &Path, extra: &[(&str, &Path)]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_brain"));
    cmd.args(["context", "--hook", "--cwd"])
        .arg(repo)
        .env_remove("BRAIN_URL")
        .env_remove("BRAIN_TOKEN")
        .env_remove("BRAIN_PROJECT")
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("BRAIN_STATE_DIR", root.join("state"))
        .env("BRAIN_MAP_WAIT_MS", MAP_WAIT);
    for (key, value) in extra {
        cmd.env(key, value);
    }
    cmd
}

fn hook(root: &Path, repo: &Path, extra: &[(&str, &Path)]) -> String {
    let out = hook_command(root, repo, extra).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/**
 * Runs `cmd` and times it from when `marker` appears, the file a blocked dependency writes as it
 * starts. Spawning the binary and its first steps happen before the clock, so load on the machine
 * does not count. A run that ends before the marker appears took no time past it
 **/
fn run_from(mut cmd: Command, marker: &Path) -> (Output, Duration) {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + RUN_WAIT;
    let mut blocked = None;
    loop {
        if blocked.is_none() && marker.exists() {
            blocked = Some(Instant::now());
        }

        if child.try_wait().unwrap().is_some() {
            break;
        }

        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("the hook did not exit in {RUN_WAIT:?}");
        }

        thread::sleep(Duration::from_millis(5));
    }
    let took = blocked.map_or(Duration::ZERO, |at| at.elapsed());
    (child.wait_with_output().unwrap(), took)
}

fn index(root: &Path, repo: &Path) {
    let out = Command::new(env!("CARGO_BIN_EXE_brain"))
        .args(["code", "index"])
        .arg(repo)
        .env("BRAIN_STATE_DIR", root.join("state"))
        .env("BRAIN_EXE", env!("CARGO_BIN_EXE_brain"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn a_fresh_repo_gets_one_line_at_once_and_a_detached_indexer() {
    let root = tempfile::tempdir().unwrap();
    let repo = repo(root.path(), 3);
    let fake = root.path().join("fake-brain");
    script(
        &fake,
        &format!(
            "#!/bin/sh\necho \"$@\" > {dir}/args\necho $$ > {dir}/pid\nexec sleep {blocked}\n",
            dir = root.path().display(),
            blocked = BLOCKED.as_secs()
        ),
    );
    let _reap = Reap(root.path().join("pid"));

    // The fake indexer blocks for 30 s from when it writes its pid, and the clock starts there
    let cmd = hook_command(root.path(), &repo, &[("BRAIN_EXE", &fake)]);
    let (out, took) = run_from(cmd, &root.path().join("pid"));
    assert!(out.status.success(), "{out:?}");
    assert!(took < NO_WAIT, "the hook waited for the indexer: {took:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("# Code map"), "{text}");
    assert!(text.contains("indexing started (4 files)"), "{text}");
    assert!(text.contains("use grep"), "{text}");

    let args = root.path().join("args");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !fs::read_to_string(&args).is_ok_and(|text| text.contains("code index")) {
        assert!(Instant::now() < deadline, "the indexer never started");
        thread::sleep(Duration::from_millis(20));
    }
    let started = fs::read_to_string(&args).unwrap();
    assert!(started.contains(&*repo.to_string_lossy()), "{started}");
}

#[test]
fn an_indexed_repo_gets_its_map_inside_the_budget_raised_toward_the_branch() {
    let root = tempfile::tempdir().unwrap();
    let repo = repo(root.path(), 60);
    git(&repo, &["switch", "-q", "-c", "feature"]);
    write(
        &repo.join("src/m7.rs"),
        "pub fn branch_only(value: u32) -> u32 {\n    shared(value)\n}\n",
    );
    git(&repo, &["commit", "-q", "-am", "branch work"]);
    // Empty commits push the big first commit out of the recent files
    for _ in 0..5 {
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "empty"]);
    }
    write(&repo.join("src/fresh.rs"), "pub fn fresh_one() {}\n");
    index(root.path(), &repo);

    let text = hook(root.path(), &repo, &[]);
    let map = text.split_once("# Code map\n\n").unwrap().1;
    let header = map.lines().next().unwrap();
    assert!(header.starts_with("repo repo @ feature ("), "{header}");
    assert!(header.contains(", 1 dirty files)"), "{header}");
    assert!(header.contains("index complete"), "{header}");
    assert!(header.ends_with("more: map/where/refs/related"), "{header}");
    assert!(
        map.lines().nth(1).unwrap().contains("62 files · src 62"),
        "{map}"
    );
    assert!(map.contains("src/m7.rs:"), "{map}");
    assert!(map.contains("src/fresh.rs:"), "{map}");
    assert!(map.contains('⋮'), "{map}");
    assert!(
        map.chars().count().div_ceil(3) <= 1024,
        "{} chars",
        map.chars().count()
    );
}

#[test]
fn a_git_that_never_answers_costs_the_map_and_not_the_session() {
    let root = tempfile::tempdir().unwrap();
    let repo = repo(root.path(), 3);
    let real = String::from_utf8(Command::new("which").arg("git").output().unwrap().stdout)
        .unwrap()
        .trim()
        .to_string();
    let shim = root.path().join("shim");
    script(
        &shim.join("git"),
        &format!(
            "#!/bin/sh\ncase \"$*\" in\n*--show-toplevel*) echo $$ > {dir}/gitpid; exec sleep {blocked};;\nesac\nexec {real} \"$@\"\n",
            dir = root.path().display(),
            blocked = BLOCKED.as_secs()
        ),
    );
    let _reap = Reap(root.path().join("gitpid"));
    let path = format!(
        "{}:{}",
        shim.display(),
        env::var("PATH").unwrap_or_default()
    );

    // The hook's own 300 ms limit is what gives up on git, so the test keeps it
    let cmd = hook_command(
        root.path(),
        &repo,
        &[
            ("PATH", Path::new(&path)),
            ("BRAIN_MAP_WAIT_MS", Path::new("300")),
        ],
    );
    // The clock starts when the stuck git does, so the time to start the hook is not counted
    let (out, took) = run_from(cmd, &root.path().join("gitpid"));
    assert!(took < NO_WAIT, "the hook waited on git: {took:?}");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("repo map unavailable (timeout)"), "{text}");
}

#[test]
fn codex_gets_the_hook_json() {
    let root = tempfile::tempdir().unwrap();
    let repo = repo(root.path(), 3);
    let fake = root.path().join("fake-brain");
    script(&fake, "#!/bin/sh\nexit 0\n");
    let mut cmd = hook_command(root.path(), &repo, &[("BRAIN_EXE", &fake)]);
    cmd.arg("--codex");
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["hookSpecificOutput"]["hookEventName"], "SessionStart");
    let text = json["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(text.contains("indexing started"), "{text}");
}

#[test]
fn the_switch_turns_the_map_off() {
    let root = tempfile::tempdir().unwrap();
    let repo = repo(root.path(), 3);
    index(root.path(), &repo);

    for value in ["off", "tools"] {
        let text = hook(root.path(), &repo, &[("BRAIN_CODE_MAP", Path::new(value))]);
        assert!(!text.contains("# Code map"), "{value}: {text}");
    }

    let text = hook(root.path(), &repo, &[("BRAIN_CODE_MAP", Path::new("on"))]);
    assert!(text.contains("# Code map"), "{text}");
}

/// A brain server that answers each request with one session context and records its request
/// line. It stops when dropped, also on a panic
struct FakeServer {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Option<mpsc::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl FakeServer {
    fn start(text: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (stop, stopped) = mpsc::channel::<()>();
        let body = serde_json::json!({ "project": "repo", "text": text, "lines": 1 }).to_string();
        let seen = Arc::clone(&requests);
        let thread = thread::spawn(move || {
            // A disconnected channel is a stop too, so a panicking test ends the thread
            while let Err(TryRecvError::Empty) = stopped.try_recv() {
                match listener.accept() {
                    Ok((stream, _)) => answer(stream, &body, &seen),
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });
        Self {
            url,
            requests,
            stop: Some(stop),
            thread: Some(thread),
        }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn answer(mut stream: TcpStream, body: &str, seen: &Mutex<Vec<String>>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&head);
    seen.lock()
        .unwrap()
        .push(head.lines().next().unwrap_or_default().to_string());
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// A saved login for `url`, as `brain login` writes it
fn login(root: &Path, url: &str) {
    let file = root.join("config/brain/credentials");
    write(&file, &format!("url = \"{url}\"\ntoken = \"t0k\"\n"));
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
}

/// An indexed repo of 20 files, then a commit of `INLINE_MAX` (64) new files the index has not seen
fn repo_with_new_files(root: &Path) -> PathBuf {
    let repo = repo(root, 20);
    index(root, &repo);
    for i in 0..64 {
        write(
            &repo.join(format!("src/new/n{i}.rs")),
            &format!("pub fn new_{i}(value: u32) -> u32 {{\n    shared(value)\n}}\n"),
        );
    }
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "new files"]);
    repo
}

fn blobs(root: &Path) -> i64 {
    let conn = Connection::open(root.join("state/code.db")).unwrap();
    conn.query_row("SELECT count(*) FROM blobs", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn the_session_start_maps_the_ready_files_and_queues_the_new_ones() {
    let root = tempfile::tempdir().unwrap();
    let repo = repo_with_new_files(root.path());
    let before = blobs(root.path());
    let fake = root.path().join("fake-brain");
    script(
        &fake,
        &format!("#!/bin/sh\necho \"$@\" >> {}/args\n", root.path().display()),
    );

    let text = hook(root.path(), &repo, &[("BRAIN_EXE", &fake)]);
    let map = text.split_once("# Code map\n\n").unwrap().1;
    let header = map.lines().next().unwrap();
    assert!(header.contains("index partial 21/85 files"), "{header}");
    assert!(map.contains("src/shared.rs:"), "{map}");
    assert!(!map.contains("src/new/"), "{map}");
    assert_eq!(blobs(root.path()), before, "the hook wrote to code.db");

    let args = root.path().join("args");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !fs::read_to_string(&args).is_ok_and(|text| text.contains("code index")) {
        assert!(Instant::now() < deadline, "the new files were never queued");
        thread::sleep(Duration::from_millis(20));
    }
    let started = fs::read_to_string(&args).unwrap();
    assert!(started.contains(&*repo.to_string_lossy()), "{started}");
}

#[test]
fn a_locked_code_db_never_delays_the_session_start_and_the_hook_makes_one_request() {
    let root = tempfile::tempdir().unwrap();
    let repo = repo_with_new_files(root.path());
    let server = FakeServer::start("# Handoff\n\nfrom the fake server\n");
    login(root.path(), &server.url);
    let fake = root.path().join("fake-brain");
    script(&fake, "#!/bin/sh\nexit 0\n");

    // Another process holds the write lock of code.db until the test ends
    let lock = Connection::open(root.path().join("state/code.db")).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let marker = root.path().join("locked");
    write(&marker, "");

    // The map's own limit stays at MAP_WAIT, so only a map that never waits passes
    let mut cmd = hook_command(root.path(), &repo, &[("BRAIN_EXE", &fake)]);
    cmd.stdin(Stdio::null());
    let (out, took) = run_from(cmd, &marker);
    assert!(out.status.success(), "{out:?}");
    assert!(took < NO_WAIT, "the hook waited on code.db: {took:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("from the fake server"), "{text}");
    assert!(text.contains("index partial 21/85 files"), "{text}");
    drop(lock);

    let requests = server.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests[0].starts_with("GET /api/context?"), "{requests:?}");
}
