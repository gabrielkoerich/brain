use std::fs::Permissions;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use std::{fs, thread};

fn brain(xdg: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_brain"));
    cmd.args(args)
        .env("XDG_CONFIG_HOME", xdg)
        .env("BRAIN_STATE_DIR", xdg.join("state"))
        .env_remove("BRAIN_URL")
        .env_remove("BRAIN_TOKEN");
    cmd
}

fn login(xdg: &Path, url: &str, token: &str) -> Output {
    let mut child = brain(xdg, &["login", "--url", url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{token}\n").as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

/// Serve one request and return its text, or an empty string after the deadline
fn serve_once(listener: TcpListener) -> JoinHandle<String> {
    listener.set_nonblocking(true).unwrap();
    thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Ok((mut stream, _)) = listener.accept() {
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let _ = stream
                    .write_all(b"HTTP/1.1 500 x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                return String::from_utf8_lossy(&buf[..n]).into_owned();
            }
            thread::sleep(Duration::from_millis(20));
        }
        String::new()
    })
}

fn request_seen(xdg: &Path, token_env: Option<&str>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = serve_once(listener);
    let mut cmd = brain(xdg, &["search", "deploy"]);
    cmd.env("BRAIN_URL", &url);
    if let Some(token) = token_env {
        cmd.env("BRAIN_TOKEN", token);
    }
    let _ = cmd.output().unwrap();
    server.join().unwrap().to_lowercase()
}

#[test]
fn login_writes_a_0600_file_and_the_file_reaches_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let out = login(dir.path(), &url, "filetoken");
    assert!(out.status.success(), "{out:?}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("filetoken"));

    let file = dir.path().join("brain/credentials");
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(login(dir.path(), &url, "second").status.success());
    assert!(fs::read_to_string(&file).unwrap().contains("second"));
    assert!(login(dir.path(), &url, "filetoken").status.success());

    let server = serve_once(listener);
    let _ = brain(dir.path(), &["search", "deploy"]).output().unwrap();
    let seen = server.join().unwrap().to_lowercase();
    assert!(seen.contains("authorization: bearer filetoken"), "{seen}");

    let seen = request_seen(dir.path(), Some("envtoken"));
    assert!(seen.contains("authorization: bearer envtoken"), "{seen}");
}

#[test]
fn a_file_others_can_read_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        login(dir.path(), "http://127.0.0.1:1", "secret")
            .status
            .success()
    );
    let file = dir.path().join("brain/credentials");
    fs::set_permissions(&file, Permissions::from_mode(0o644)).unwrap();
    let out = brain(dir.path(), &["search", "x"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("chmod 600"), "{stderr}");
    assert!(!stderr.contains("secret"));
}

#[test]
fn context_as_a_hook_is_silent_with_no_credentials_and_no_server() {
    let dir = tempfile::tempdir().unwrap();
    let out = brain(dir.path(), &["context", "--hook", "--project", "x"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{out:?}");
}

/// Answer one request with a 403 and return the request text
fn forbid_once(listener: TcpListener) -> JoinHandle<String> {
    listener.set_nonblocking(true).unwrap();
    thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Ok((mut stream, _)) = listener.accept() {
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let request = read_request(&mut stream);
                let body = r#"{"error":"no write access"}"#;
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 403 Forbidden\r\nx-brain: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
                return request;
            }
            thread::sleep(Duration::from_millis(20));
        }
        String::new()
    })
}

/// The headers and the whole body, which can arrive in more than one read
fn read_request(stream: &mut TcpStream) -> String {
    let mut seen = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = stream.read(&mut buf).unwrap_or(0);
        if n == 0 {
            break;
        }

        seen.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&seen);
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            continue;
        };
        let length = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if body.len() >= length {
            break;
        }
    }
    String::from_utf8_lossy(&seen).into_owned()
}

#[test]
fn remember_goes_to_the_server_with_defaults_and_shows_a_403() {
    let dir = tempfile::tempdir().unwrap();
    let mut bodies = Vec::new();
    for _ in 0..2 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        assert!(login(dir.path(), &url, "filetoken").status.success());
        let server = forbid_once(listener);
        // No brain.toml in the working directory, so only the server path can work
        let out = brain(
            dir.path(),
            &[
                "remember",
                "--type",
                "learning",
                "--topic",
                "deploy",
                "--project",
                "p",
                "--name",
                "n",
                "--body",
                "b",
                "--wait",
            ],
        )
        .current_dir(dir.path())
        .env_remove("BRAIN_AGENT")
        .env_remove("BRAIN_SESSION")
        .output()
        .unwrap();
        let seen = server.join().unwrap();
        assert!(seen.starts_with("POST /api/remember"), "{seen}");
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("403") && stderr.contains("no write access"),
            "{stderr}"
        );
        let body = seen.split("\r\n\r\n").nth(1).unwrap().to_string();
        bodies.push(serde_json::from_str::<serde_json::Value>(&body).unwrap());
    }
    assert_eq!(bodies[0]["agent"], "cli");
    assert_eq!(bodies[0]["scope"], "project");
    assert_eq!(bodies[0]["project"], "p");
    assert_eq!(bodies[0]["idempotency_key"], bodies[1]["idempotency_key"]);
    assert_ne!(bodies[0]["session"], bodies[1]["session"]);
}

/// Answer every request with a 502 until the guard drops, and record each request line
struct BadGateway {
    url: String,
    seen: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl Drop for BadGateway {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn bad_gateway() -> BadGateway {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let (log, halt) = (Arc::clone(&seen), Arc::clone(&stop));
    thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !halt.load(Ordering::SeqCst) && Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let text = String::from_utf8_lossy(&buf[..n]).into_owned();
            log.lock()
                .unwrap()
                .push(text.lines().next().unwrap_or("").to_string());
            let _ = stream.write_all(
                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    BadGateway { url, seen, stop }
}

#[test]
fn capture_queues_behind_a_spooled_remember_while_the_server_answers_502() {
    let dir = tempfile::tempdir().unwrap();
    let spooled = |url: &str, args: &[&str]| {
        let out = brain(dir.path(), args)
            .env("BRAIN_URL", url)
            .env("BRAIN_TOKEN", "t")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    // Nothing listens on port 1, so the remember goes to the spool
    spooled(
        "http://127.0.0.1:1",
        &["remember", "--name", "first", "--body", "older write"],
    );

    let proxy = bad_gateway();
    spooled(&proxy.url, &["capture", "newer write"]);

    let seen = proxy.seen.lock().unwrap().clone();
    assert!(
        !seen.is_empty() && seen.iter().all(|line| line.contains("api/remember")),
        "capture was sent ahead of the older write: {seen:?}"
    );
    let queued = fs::read_dir(dir.path().join("state/spool/writes"))
        .unwrap()
        .flatten()
        .filter(|file| file.path().extension().is_some_and(|ext| ext == "json"))
        .count();
    assert_eq!(queued, 2);
}
