use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{Sender, TryRecvError};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use brain::store::db::Written;
use brain::testing::{BLOCKED, NO_WAIT, warm_up};
use brain::vault::session::CAPTURE_URL_TIMEOUT;

#[test]
fn upkeep_with_nothing_to_report_prints_no_path_and_writes_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    let config_path = dir.path().join("brain.toml");
    fs::write(
        &config_path,
        format!(
            "vault = \"{vault}\"\ndata_dir = \"{data}\"\n\n[[sources]]\nname = \"vault\"\npath = \"{vault}\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n",
            vault = vault.display(),
            data = dir.path().join("data").display(),
        ),
    )
    .unwrap();

    for (args, want) in [
        (&["decay"][..], "decay applied: 0 moves, no report\n"),
        (
            &["consolidate"],
            "consolidate applied: 0 changes, no report\n",
        ),
        (&["lint"], "lint: 0 findings, no report\n"),
        (&["lint", "--scopes"], "lint: 0 findings, no report\n"),
    ] {
        let out = output(&config_path, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), want);
    }
    assert!(!vault.join("inbox").exists(), "a run left a report");
}

#[test]
fn remember_edit_and_forget_from_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let data = dir.path().join("data");
    fs::create_dir_all(&vault).unwrap();
    fs::create_dir_all(&data).unwrap();
    let config_path = dir.path().join("brain.toml");
    fs::write(
        &config_path,
        format!(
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
        ),
    )
    .unwrap();

    let first = run(
        &config_path,
        &[
            "remember",
            "--name",
            "cli-note",
            "--scope",
            "global",
            "--body",
            "## Note\n\ncliword one\n",
            "--agent",
            "claude",
            "--session",
            "s1",
            "--idempotency-key",
            "cli-1",
        ],
    );
    let again = run(
        &config_path,
        &[
            "remember",
            "--name",
            "cli-note",
            "--scope",
            "global",
            "--body",
            "## Note\n\ncliword two\n",
            "--agent",
            "claude",
            "--session",
            "s1",
            "--idempotency-key",
            "cli-1",
        ],
    );
    assert_eq!(first.id, again.id);
    assert_eq!(first.rev, again.rev);
    let file = fs::read_to_string(vault.join("global/cli-note.md")).unwrap();
    assert!(file.contains("cliword one"), "{file}");
    assert!(!file.contains("cliword two"), "{file}");
    assert!(file.contains("agent: claude"), "{file}");

    let edited = run(
        &config_path,
        &[
            "edit",
            &first.id,
            "--rev",
            &first.rev.to_string(),
            "--section",
            "Note",
            "--body",
            "cliword three",
            "--agent",
            "claude",
            "--session",
            "s1",
            "--idempotency-key",
            "cli-2",
        ],
    );
    assert_eq!(edited.rev, first.rev + 1);
    let file = fs::read_to_string(vault.join("global/cli-note.md")).unwrap();
    assert!(file.contains("cliword three"), "{file}");
    assert!(!file.contains("cliword one"), "{file}");

    let forgotten = run(
        &config_path,
        &[
            "forget",
            &edited.id,
            "--rev",
            &edited.rev.to_string(),
            "--reason",
            "done",
            "--agent",
            "claude",
            "--session",
            "s1",
            "--idempotency-key",
            "cli-3",
        ],
    );
    assert_eq!(forgotten.status, "superseded");
    let file = fs::read_to_string(vault.join("global/cli-note.md")).unwrap();
    assert!(file.contains("status: superseded"), "{file}");

    let hand = run(
        &config_path,
        &[
            "handoff",
            "--project",
            "shop",
            "--body",
            "cli shift\n",
            "--agent",
            "claude",
            "--session",
            "s1",
            "--idempotency-key",
            "cli-hand",
        ],
    );
    let file = fs::read_to_string(vault.join("projects/shop/handoff.md")).unwrap();
    assert!(file.contains("cli shift"), "{file}");
    assert_eq!(hand.rev, 1);

    let proposed = run(
        &config_path,
        &[
            "remember",
            "--name",
            "cli-rule",
            "--scope",
            "global",
            "--body",
            "promote me\n",
            "--agent",
            "claude",
            "--session",
            "s1",
            "--idempotency-key",
            "cli-propose",
            "--propose-always",
        ],
    );
    let file = fs::read_to_string(vault.join("global/cli-rule.md")).unwrap();
    assert!(!file.contains("always: true"), "{file}");
    let inbox = fs::read_to_string(vault.join("inbox/proposed-always.md")).unwrap();
    assert!(inbox.contains(&proposed.id), "{inbox}");
    let approved = run(&config_path, &["rule", "approve", &proposed.id]);
    assert_eq!(approved.id, proposed.id);
    let file = fs::read_to_string(vault.join("global/cli-rule.md")).unwrap();
    assert!(file.contains("always: true"), "{file}");
    let inbox = fs::read_to_string(vault.join("inbox/proposed-always.md")).unwrap();
    assert!(!inbox.contains(&proposed.id), "{inbox}");
}

fn output(config: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_brain"));
    cmd.arg("--config").arg(config).args(args);
    cmd.env_remove("BRAIN_URL");
    cmd.env_remove("BRAIN_TOKEN");
    // The owner's credentials and spool stay out of the test
    let home = config.parent().unwrap();
    cmd.env("XDG_CONFIG_HOME", home.join("config"));
    cmd.env("BRAIN_STATE_DIR", home.join("state"));
    cmd.output().unwrap()
}

fn run(config: &Path, args: &[&str]) -> Written {
    let output = output(config, args);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "status {}\nstdout {stdout}\nstderr {stderr}",
        output.status
    );
    serde_json::from_str(&stdout).unwrap_or_else(|err| panic!("{err}\n{stdout}"))
}

#[test]
fn a_cli_write_while_brain_is_down_is_saved_locally() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let state = dir.path().join("state");
    let brain = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_brain"))
            .args(args)
            .current_dir(dir.path())
            .env("BRAIN_URL", &dead)
            .env("BRAIN_TOKEN", "t")
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("BRAIN_STATE_DIR", &state)
            .output()
            .unwrap()
    };
    let saved = "queued, sending to brain in the background (";
    let out = brain(&["remember", "--name", "n", "--body", "downword"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with(saved),
        "{out:?}"
    );
    let out = brain(&[
        "edit",
        "index:1",
        "--rev",
        "1",
        "--section",
        "S",
        "--body",
        "x",
    ]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with(saved),
        "{out:?}"
    );

    let mut writes: Vec<serde_json::Value> = fs::read_dir(state.join("spool/writes"))
        .unwrap()
        .flatten()
        .map(|file| serde_json::from_slice(&fs::read(file.path()).unwrap()).unwrap())
        .collect();
    writes.sort_by_key(|write| write["path"].as_str().unwrap_or_default().to_string());
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0]["path"], "api/edit");
    assert_eq!(writes[0]["body"]["spooled"], true);
    assert_eq!(writes[1]["path"], "api/remember");
    assert_eq!(writes[1]["body"]["body"], "downword");

    let status = brain(&["collect", "--status"]);
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(stdout.contains("0 sessions, 2 writes"), "{stdout}");
}

/// Signals the thread that holds the lock to let go when the test ends, even on a panic
struct Release(Sender<()>);

impl Drop for Release {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

#[test]
fn a_cli_write_beside_a_held_spool_lock_is_spooled_without_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    fs::create_dir_all(state.join("spool")).unwrap();
    let lock = fs::File::create(state.join("spool/writes.lock")).unwrap();
    let (locked, is_locked) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let _release = Release(release);
    thread::spawn(move || {
        lock.lock().unwrap();
        let _ = locked.send(());
        let _ = released.recv_timeout(BLOCKED);
    });
    is_locked.recv_timeout(NO_WAIT).unwrap();
    // Nothing listens, a write that got past the lock would end as unreachable too
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());

    warm_up(Path::new(env!("CARGO_BIN_EXE_brain")));
    let started = Instant::now();
    let out = Command::new(env!("CARGO_BIN_EXE_brain"))
        .args(["remember", "--name", "n", "--body", "lockword", "--wait"])
        .current_dir(dir.path())
        .env("BRAIN_URL", &url)
        .env("BRAIN_TOKEN", "t")
        .env("BRAIN_EXE", "/usr/bin/true")
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("BRAIN_STATE_DIR", &state)
        .output()
        .unwrap();
    let took = started.elapsed();
    assert!(out.status.success(), "{out:?}");
    assert!(took < NO_WAIT, "brain remember waited {took:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with("queued locally"),
        "{out:?}"
    );
    let writes: Vec<_> = fs::read_dir(state.join("spool/writes"))
        .unwrap()
        .flatten()
        .filter(|file| file.path().extension().is_some_and(|ext| ext == "json"))
        .collect();
    assert_eq!(writes.len(), 1);
    assert!(
        fs::read_to_string(writes[0].path())
            .unwrap()
            .contains("lockword")
    );
    drop(listener);
}

/// What a fake server on a local port answers to every request
enum Answer {
    /// A status with brain's header
    Brain(u16),
    /// Accepts the connection and never answers
    Hang,
    /// Holds the request for this many milliseconds, then saves the page
    Slow(u64),
}

/// When a `Hang` connection was accepted, and when the client closed it
type Hold = (Instant, Option<Instant>);

/// Stops the fake server when the test ends, also on a panic
struct Fake {
    url: String,
    holds: Arc<Mutex<Vec<Hold>>>,
    _stop: Sender<()>,
}

impl Fake {
    /// Each held connection's accept and close, once the client closed them all
    fn closed_holds(&self) -> Vec<(Instant, Instant)> {
        let deadline = Instant::now() + NO_WAIT;
        loop {
            let holds = self.holds.lock().unwrap().clone();
            let closed: Vec<(Instant, Instant)> = holds
                .iter()
                .filter_map(|(accepted, closed)| Some((*accepted, (*closed)?)))
                .collect();
            if !holds.is_empty() && closed.len() == holds.len() {
                return closed;
            }

            assert!(
                Instant::now() < deadline,
                "the client never closed every connection: {holds:?}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Reads what each held connection sent and notes when the client closed it
fn watch(hung: &mut Vec<(TcpStream, usize)>, holds: &Mutex<Vec<Hold>>) {
    let mut buf = [0u8; 8192];
    hung.retain_mut(|(stream, at)| {
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(err) if err.kind() == ErrorKind::WouldBlock => return true,
                Err(_) => break,
            }
        }

        holds.lock().unwrap()[*at].1 = Some(Instant::now());
        false
    });
}

fn fake_server(answer: Answer) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (stop, stopped) = mpsc::channel::<()>();
    let holds = Arc::new(Mutex::new(Vec::new()));
    let noted = Arc::clone(&holds);
    thread::spawn(move || {
        let mut held = Vec::new();
        let mut hung = Vec::new();
        while let Err(TryRecvError::Empty) = stopped.try_recv() {
            watch(&mut hung, &noted);
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            if matches!(answer, Answer::Hang) {
                stream.set_nonblocking(true).unwrap();
                let mut noted = noted.lock().unwrap();
                hung.push((stream, noted.len()));
                noted.push((Instant::now(), None));
                continue;
            }

            if let Answer::Brain(status) = answer {
                stream.set_nonblocking(false).unwrap();
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf);
                let body = "{\"error\":\"internal\"}";
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nx-brain: 1\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
            if let Answer::Slow(millis) = answer {
                stream.set_nonblocking(false).unwrap();
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf);
                let end = Instant::now() + Duration::from_millis(millis);
                while Instant::now() < end {
                    if !matches!(stopped.try_recv(), Err(TryRecvError::Empty)) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                let body = r#"{"target":"inbox","path":"inbox/saved-page.md"}"#;
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nx-brain: 1\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
            held.push(stream);
        }
    });
    Fake {
        url,
        holds,
        _stop: stop,
    }
}

/// `brain capture capword`, killed and failed if it runs past `BLOCKED`
fn capture_against(url: &str, dir: &Path) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_brain"))
        .args(["capture", "capword"])
        .current_dir(dir)
        .env("BRAIN_URL", url)
        .env("BRAIN_TOKEN", "t")
        .env("BRAIN_EXE", "/usr/bin/true")
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("BRAIN_STATE_DIR", dir.join("state"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + BLOCKED;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("brain capture did not exit in {BLOCKED:?}");
        }

        thread::sleep(Duration::from_millis(5));
    }
    child.wait_with_output().unwrap()
}

fn spooled_writes(dir: &Path) -> Vec<PathBuf> {
    let Ok(files) = fs::read_dir(dir.join("state/spool/writes")) else {
        return Vec::new();
    };
    files
        .flatten()
        .map(|file| file.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect()
}

#[test]
fn a_5xx_from_brain_spools_a_capture_instead_of_failing_it() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_server(Answer::Brain(500));
    let out = capture_against(&server.url, dir.path());
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with("queued locally"),
        "{out:?}"
    );
    let files = spooled_writes(dir.path());
    assert_eq!(files.len(), 1);
    assert!(fs::read_to_string(&files[0]).unwrap().contains("capword"));
}

#[test]
fn a_server_that_never_answers_never_holds_a_capture() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_server(Answer::Hang);
    // A write already waits, so the flush meets the hung server before the direct post does
    let state = dir.path().join("state/spool/writes");
    fs::create_dir_all(&state).unwrap();
    let now = Command::new("date")
        .args(["-u", "+%Y%m%dT%H%M%S"])
        .output()
        .unwrap();
    let stamp = String::from_utf8(now.stdout).unwrap();
    fs::write(
        state.join(format!("{}000000000Z-old.json", stamp.trim())),
        r#"{"path":"api/remember","body":{"name":"old","body":"oldword"}}"#,
    )
    .unwrap();
    let out = capture_against(&server.url, dir.path());
    assert!(out.status.success(), "{out:?}");
    // The time from the first connection to the last close is what the server held the capture.
    // Starting the binary and syncing the spooled write to disk come before and after it
    let holds = server.closed_holds();
    let first = holds.iter().map(|hold| hold.0).min().unwrap();
    let last = holds.iter().map(|hold| hold.1).max().unwrap();
    let took = last - first;
    assert!(took < NO_WAIT, "brain capture waited {took:?}");
    assert_eq!(spooled_writes(dir.path()).len(), 2);
}

#[derive(Clone, Copy)]
enum State {
    Kept,
    Missing,
}

fn capture_url(url: &str, dir: &Path, state: State) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_brain"));
    cmd.args(["capture", "--url", "http://example.invalid/slow"])
        .current_dir(dir)
        .env("BRAIN_URL", url)
        .env("BRAIN_TOKEN", "t")
        .env("BRAIN_EXE", "/usr/bin/true")
        .env("XDG_CONFIG_HOME", dir.join("config"));
    match state {
        State::Kept => {
            cmd.env("BRAIN_STATE_DIR", dir.join("state"));
        }
        State::Missing => {
            cmd.env_remove("BRAIN_STATE_DIR")
                .env_remove("XDG_STATE_HOME")
                .env_remove("HOME");
        }
    }
    cmd.output().unwrap()
}

#[test]
fn a_capture_of_a_page_that_takes_4_s_prints_the_saved_line() {
    let dir = tempfile::tempdir().unwrap();
    // Just over the 4 s write bound, as while the server fetches a slow page
    let server = fake_server(Answer::Slow(4_200));
    let out = capture_url(&server.url, dir.path(), State::Kept);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "inbox/saved-page.md",
        "{out:?}"
    );
    assert_eq!(spooled_writes(dir.path()), Vec::<PathBuf>::new());
}

#[test]
fn a_capture_with_no_state_folder_waits_past_the_write_bound_for_a_page() {
    // The server fetches a page for up to 10 s, so the bound must outlast that
    assert!(CAPTURE_URL_TIMEOUT > Duration::from_secs(10));
    let dir = tempfile::tempdir().unwrap();
    let server = fake_server(Answer::Slow(4_200));
    let out = capture_url(&server.url, dir.path(), State::Missing);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "inbox/saved-page.md",
        "{out:?}"
    );
}

#[test]
fn a_capture_lands_after_a_spool_file_named_in_the_future() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_server(Answer::Brain(500));
    let state = dir.path().join("state/spool/writes");
    fs::create_dir_all(&state).unwrap();
    fs::write(
        state.join("29990101T000000000000000Z-future.json"),
        r#"{"path":"api/remember","body":{"name":"old","body":"oldword"}}"#,
    )
    .unwrap();
    let out = capture_against(&server.url, dir.path());
    assert!(out.status.success(), "{out:?}");
    let mut names: Vec<String> = spooled_writes(dir.path())
        .iter()
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names[0].ends_with("-future.json"), "{names:?}");
}
