use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use brain::serve::http::Server;
use brain::store::db::Writer;
use brain::testing::{NO_WAIT, warm_up};
use brain::text::entries::Learnings;
use brain::upkeep::learn::{DISTILLED, Distiller};
use brain::vault::session::{Session, Turn};
use brain::{
    config,
    serve::{http, token},
    store::sqlite,
    upkeep::ingest,
    vault::session,
};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(20);

fn eventually(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Kills the fake `brain save` when the test ends, also on a panic
struct Reap(PathBuf);

impl Drop for Reap {
    fn drop(&mut self) {
        if let Ok(pid) = fs::read_to_string(&self.0) {
            let _ = Command::new("kill").arg(pid.trim()).status();
        }
    }
}

#[test]
fn the_stop_hook_exits_at_once_with_no_decision_while_a_slow_save_runs() {
    let dir = tempfile::tempdir().unwrap();
    let pid = dir.path().join("save.pid");
    let fake = dir.path().join("fake-brain");
    fs::write(
        &fake,
        format!("#!/bin/sh\necho $$ > {}\nexec sleep 30\n", pid.display()),
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let _reap = Reap(pid.clone());
    let input = json!({
        "session_id": "s1",
        "transcript_path": dir.path().join("s1.jsonl"),
        "cwd": dir.path(),
        "hook_event_name": "Stop",
    });

    warm_up(Path::new(env!("CARGO_BIN_EXE_brain")));
    for args in [&["save", "--hook"][..], &["handoff", "check", "--hook"][..]] {
        let started = Instant::now();
        let mut hook = Command::new(env!("CARGO_BIN_EXE_brain"))
            .args(args)
            .current_dir(dir.path())
            .env("BRAIN_EXE", &fake)
            .env("BRAIN_STATE_DIR", dir.path().join("state"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        hook.stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let out = hook.wait_with_output().unwrap();
        let took = started.elapsed();
        assert!(out.status.success(), "{out:?}");
        assert!(took < NO_WAIT, "{args:?} took {took:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("decision"));
        eventually("the save never started", || pid.exists());
        let _ = Command::new("kill")
            .arg(fs::read_to_string(&pid).unwrap().trim())
            .status();
        fs::remove_file(&pid).unwrap();
    }
}

#[derive(Default)]
struct Stub {
    calls: AtomicUsize,
    texts: Mutex<Vec<String>>,
    /// The first call waits on this until the test drops its sender, also on a panic
    hold: Mutex<Option<mpsc::Receiver<()>>>,
}

impl Distiller for Stub {
    fn ready(&self) -> bool {
        true
    }

    fn map(&self, text: &str) -> anyhow::Result<Learnings> {
        self.texts.lock().unwrap().push(text.to_string());
        self.calls.fetch_add(1, Ordering::SeqCst);
        let hold = self.hold.lock().unwrap().take();
        if let Some(hold) = hold {
            let _ = hold.recv_timeout(WAIT);
        }
        Ok(Learnings {
            gotchas: vec!["The stub gotcha about deploys".into()],
            facts: vec!["The owner likes ibexes".into()],
            open_threads: vec!["Is the README current?".into()],
            goal: "Ship the background save".into(),
            state: "The queue works".into(),
            next: "Open the PR".into(),
            ..Learnings::default()
        })
    }
}

struct Tree {
    _dir: tempfile::TempDir,
    vault: PathBuf,
    index: PathBuf,
    base: String,
    token: String,
    stub: Arc<Stub>,
    _server: Server,
}

fn tree() -> Tree {
    tree_with(0, Stub::default())
}

fn tree_with(idle_secs: u64, stub: Stub) -> Tree {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let vault = root.join("vault");
    let data = root.join("data");
    fs::create_dir_all(vault.join("projects/alpha")).unwrap();
    fs::write(
        vault.join("projects/alpha/note.md"),
        "---\ntitle: Alpha\nscope: project\nproject: alpha\n---\n\nalpha\n",
    )
    .unwrap();
    fs::create_dir_all(&data).unwrap();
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
        [distill]
        idle_secs = {idle_secs}
        "#,
        vault = vault.display(),
        data = data.display(),
    ))
    .unwrap();
    ingest::run(&config).unwrap();
    let index = config.index_db();
    let token = token::add(&config, "agent").unwrap();
    let acl = root.join("acl.toml");
    fs::write(
        &acl,
        "[client.agent]\ngrants = [{ scope = \"*\", perm = \"admin\" }]\n",
    )
    .unwrap();
    let writer = Writer::open(&config).unwrap();
    let stub = Arc::new(stub);
    let distiller: Arc<dyn Distiller> = Arc::<Stub>::clone(&stub);
    let server = http::spawn_distilling(
        config,
        writer,
        &acl,
        "127.0.0.1:0".parse().unwrap(),
        distiller,
    )
    .unwrap();
    Tree {
        base: server.base(),
        _dir: dir,
        vault,
        index,
        token,
        stub,
        _server: server,
    }
}

impl Tree {
    fn post(&self, path: &str, body: Value) -> Value {
        ureq::post(format!("{}{path}", self.base))
            .header("authorization", &format!("Bearer {}", self.token))
            .send_json(body)
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap()
    }

    fn push(&self, hash: &str, said: &str) -> Value {
        self.push_turns(hash, &[said])
    }

    /// One `## user` section per turn, as the archive grows while the session goes on
    fn push_turns(&self, hash: &str, turns: &[&str]) -> Value {
        // The real renderer, whose title and turn count change with every push
        let session = Session {
            agent: "claude".into(),
            id: "sess-1".into(),
            title: Some("A session".into()),
            started: Some("2020-01-01T00:00:00Z".into()),
            turns: turns
                .iter()
                .map(|said| Turn::User((*said).to_string()))
                .collect(),
            ..Default::default()
        };
        let text = session::render(&session, "alpha");
        self.post(
            "/api/sessions",
            json!({
                "agent": "claude", "id": "sess-1", "hash": hash, "mtime": 1,
                "text": text, "started": "2020-01-01T00:00:00Z"
            }),
        )
    }

    fn queued(&self) -> Value {
        let health: Value = ureq::get(format!("{}/health", self.base))
            .call()
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap();
        health["jobs"]["distill"]["queued"].clone()
    }

    fn calls(&self) -> usize {
        self.stub.calls.load(Ordering::SeqCst)
    }

    fn texts(&self) -> Vec<String> {
        self.stub.texts.lock().unwrap().clone()
    }

    /// The session hash the last finished distill covered, the last thing a distill writes
    fn distilled_hash(&self) -> Option<String> {
        let conn = sqlite::open_reader(&self.index).unwrap();
        conn.query_row(
            "SELECT hash FROM checkpoints WHERE source = ?1 AND external_id = ?2",
            [DISTILLED, "claude:sess-1"],
            |row| row.get(0),
        )
        .ok()
    }

    /// True when the server distilled the session at its last pushed hash
    fn distilled(&self) -> bool {
        let asked = self.post("/api/distill", json!({ "agent": "claude", "id": "sess-1" }));
        asked["queued"] == json!(false) && self.queued() == json!(0)
    }
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

#[test]
fn a_pushed_session_becomes_learnings_and_a_handoff_once() {
    let tree = tree();
    let handoff = tree.vault.join("projects/alpha/handoff.md");
    let entries = tree
        .vault
        .join("projects/alpha/learnings/gotchas/entries.md");

    assert_eq!(tree.push("h1", "first")["written"], json!(true));
    eventually("no handoff", || {
        read(&handoff).contains("Next: Open the PR")
    });
    eventually("no learning", || read(&entries).contains("The stub gotcha"));
    let text = read(&handoff);
    assert!(text.contains("Goal: Ship the background save"), "{text}");
    assert!(text.contains("State: The queue works"), "{text}");
    assert!(
        text.contains("Open questions: Is the README current?"),
        "{text}"
    );
    assert!(text.contains("agent: brain"), "{text}");
    // The handoff lands before the distill records the hash it covered, so the test waits for that
    eventually("the distill never recorded h1", || {
        tree.distilled_hash().as_deref() == Some("h1")
    });
    assert_eq!(tree.queued(), json!(0));
    assert_eq!(tree.calls(), 1);
    // The session is new since the start, so its notes take every grant of the client
    assert!(tree.vault.join("personal").exists());

    // The same content again, by push or by `brain save`, queues nothing
    assert_eq!(tree.push("h1", "first")["written"], json!(false));
    let asked = tree.post("/api/distill", json!({ "agent": "claude", "id": "sess-1" }));
    assert_eq!(asked["queued"], json!(false));
    assert_eq!(tree.queued(), json!(0));
    thread::sleep(Duration::from_millis(200));
    assert_eq!(tree.calls(), 1);

    // An agent's own handoff, written after the session started, wins over the distilled one
    tree.post(
        "/api/handoff",
        json!({
            "project": "alpha", "body": "Goal: the agent's own words\n",
            "agent": "claude", "session": "mcp", "idempotency_key": "own"
        }),
    );
    assert_eq!(tree.push("h2", "second")["written"], json!(true));
    eventually("the distill never recorded h2", || {
        tree.distilled_hash().as_deref() == Some("h2")
    });
    assert_eq!(tree.calls(), 2);
    assert_eq!(tree.queued(), json!(0));
    let text = read(&handoff);
    assert!(text.contains("the agent's own words"), "{text}");
    assert!(!text.contains("Ship the background save"), "{text}");
}

#[test]
fn text_whose_pusher_a_restart_forgot_is_distilled_for_its_project_alone() {
    let tree = tree();
    // A push that landed before the server started. Its client said that it changed nothing
    let raw = tree.index.with_file_name("raw/claude/2020-01/sess-1.md");
    fs::create_dir_all(raw.parent().unwrap()).unwrap();
    fs::write(raw, "---\ntype: session\n---\n\n## user\n\nleft over\n").unwrap();
    let index = rusqlite::Connection::open(&tree.index).unwrap();
    for source in ["sessions", DISTILLED] {
        index
            .execute(
                "INSERT INTO checkpoints (source, external_id, hash, mtime) VALUES (?1, 'claude:sess-1', 'h0', 1)",
                [source],
            )
            .unwrap();
    }
    let covered = |hash: &str| {
        tree.push(hash, hash);
        eventually("the push was never distilled", || {
            tree.distilled_hash().as_deref() == Some(hash)
        });
    };
    covered("h1");
    let gotchas = "projects/alpha/learnings/gotchas/entries.md";
    assert!(tree.vault.join(gotchas).exists());
    assert!(!tree.vault.join("personal").exists());
    // The server never learns who pushed the start of it
    covered("h2");
    assert!(!tree.vault.join("personal").exists());
}

#[test]
fn a_push_while_the_session_is_distilled_is_distilled_too() {
    let (release, hold) = mpsc::channel();
    let stub = Stub {
        hold: Mutex::new(Some(hold)),
        ..Stub::default()
    };
    let tree = tree_with(0, stub);

    assert_eq!(tree.push_turns("h1", &["turn one"])["written"], json!(true));
    eventually("the first distill never started", || tree.calls() == 1);
    assert_eq!(
        tree.push_turns("h2", &["turn one", "turn two"])["written"],
        json!(true)
    );
    drop(release);

    eventually("the session end was never distilled", || tree.calls() == 2);
    eventually("the last push stayed undistilled", || tree.distilled());
    let texts = tree.texts();
    assert!(texts[1].contains("turn two"), "{texts:?}");
    assert!(!texts[1].contains("turn one"), "{texts:?}");
}

#[test]
fn a_live_session_is_distilled_once_it_is_idle_and_only_its_new_part() {
    let (release, hold) = mpsc::channel();
    let stub = Stub {
        hold: Mutex::new(Some(hold)),
        ..Stub::default()
    };
    let tree = tree_with(1, stub);
    let mut turns = vec!["turn zero".to_string()];
    let push = |hash: &str, turns: &[String]| {
        let turns: Vec<&str> = turns.iter().map(String::as_str).collect();
        assert_eq!(tree.push_turns(hash, &turns)["written"], json!(true));
    };
    push("h0", &turns);
    eventually("the first distill never started", || tree.calls() == 1);

    // The first distill stays held, so a push that waited on it would pass the bound
    let started = Instant::now();
    for turn in 1..=5 {
        turns.push(format!("turn {turn}"));
        push(&format!("h{turn}"), &turns);
    }
    assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
    assert_eq!(tree.calls(), 1);
    assert_eq!(tree.queued(), json!(1), "each push queued its own job");
    drop(release);

    eventually("the idle session was not distilled", || tree.calls() == 2);
    eventually("the last push stayed undistilled", || tree.distilled());
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(tree.calls(), 2);
    let text = &tree.texts()[1];
    for turn in 1..=5 {
        assert!(text.contains(&format!("turn {turn}")), "{text}");
    }
    assert!(!text.contains("turn zero"), "{text}");
    assert!(text.contains("project: alpha"), "{text}");
}

const MEMORY_DIR: &str = "-Users-alice-Projects-alpha";

/// A temp HOME with one Claude project folder, its memory files invented for the test
struct Home {
    _dir: tempfile::TempDir,
    root: PathBuf,
    state: PathBuf,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let state = dir.path().join("state");
        fs::create_dir_all(home.join("Projects/alpha")).unwrap();
        Self {
            _dir: dir,
            root: home,
            state,
        }
    }

    fn memory(&self, name: &str) -> PathBuf {
        self.root
            .join(".claude/projects")
            .join(MEMORY_DIR)
            .join("memory")
            .join(name)
    }

    fn write(&self, name: &str, body: &str) {
        let file = self.memory(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            file,
            format!("---\nname: {name}\ntype: feedback\n---\n\n{body}\n"),
        )
        .unwrap();
    }

    /// `brain save` as the Stop hook starts it, against `url`
    fn save(&self, url: &str, token: &str) -> Output {
        let out = Command::new(env!("CARGO_BIN_EXE_brain"))
            .args(["save", "--session", "memory-test"])
            .env("HOME", &self.root)
            .env("BRAIN_URL", url)
            .env("BRAIN_TOKEN", token)
            .env("BRAIN_STATE_DIR", &self.state)
            .env("BRAIN_EXE", "/usr/bin/true")
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        out
    }

    fn spooled(&self) -> usize {
        fs::read_dir(self.state.join("spool/writes")).map_or(0, |files| {
            files
                .flatten()
                .filter(|file| file.path().extension().is_some_and(|ext| ext == "json"))
                .count()
        })
    }
}

impl Tree {
    /// The path and rev of each note that holds the memory file `name`
    fn memory_notes(&self, name: &str) -> Vec<(String, i64)> {
        let conn = sqlite::open_reader(&self.index).unwrap();
        let mut stmt = conn
            .prepare("SELECT path, rev FROM docs WHERE source = ?1")
            .unwrap();
        stmt.query_map([format!("claude:memory/{MEMORY_DIR}/{name}")], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }
}

fn dead_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("http://127.0.0.1:{port}")
}

#[test]
fn a_memory_file_lands_once_and_an_edit_updates_the_same_note() {
    let tree = tree();
    let home = Home::new();
    let note = tree.vault.join("projects/alpha/memory/rule.md");
    let path = "vault/projects/alpha/memory/rule.md".to_string();

    home.write("rule.md", "Deploys go through the deploy script");
    home.save(&tree.base, &tree.token);
    assert!(read(&note).contains("the deploy script"), "{}", read(&note));
    assert!(read(&note).contains("agent: claude"), "{}", read(&note));
    assert_eq!(tree.memory_notes("rule.md"), [(path.clone(), 1)]);

    home.write("rule.md", "Deploys go through setup.sh up");
    home.save(&tree.base, &tree.token);
    let text = read(&note);
    assert!(text.contains("setup.sh up"), "{text}");
    assert!(!text.contains("deploy script"), "{text}");
    assert_eq!(tree.memory_notes("rule.md"), [(path.clone(), 2)]);

    // Nothing changed, so the second save writes neither the note nor the state
    let note_mtime = fs::metadata(&note).unwrap().modified().unwrap();
    let state = home.state.join("memory.json");
    let state_mtime = fs::metadata(&state).unwrap().modified().unwrap();
    let out = home.save(&tree.base, &tree.token);
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("save: memory"),
        "{out:?}"
    );
    assert_eq!(fs::metadata(&note).unwrap().modified().unwrap(), note_mtime);
    assert_eq!(
        fs::metadata(&state).unwrap().modified().unwrap(),
        state_mtime
    );
    assert_eq!(tree.memory_notes("rule.md"), [(path.clone(), 2)]);

    home.write("deploy.md", "The build host runs the live brain");
    home.save(&tree.base, &tree.token);
    assert_eq!(
        tree.memory_notes("deploy.md"),
        [("vault/projects/alpha/memory/deploy.md".to_string(), 1)]
    );

    // A file deleted on disk leaves its note in brain
    fs::remove_file(home.memory("rule.md")).unwrap();
    home.save(&tree.base, &tree.token);
    assert!(read(&note).contains("setup.sh up"), "{}", read(&note));
    assert_eq!(tree.memory_notes("rule.md"), [(path, 2)]);
}

#[test]
fn a_memory_file_saved_while_brain_is_down_lands_once_when_it_is_back() {
    let tree = tree();
    let home = Home::new();
    let dead = dead_url();
    home.write("rule.md", "Deploys go through the deploy script");

    home.save(&dead, &tree.token);
    assert_eq!(home.spooled(), 1);
    assert_eq!(tree.memory_notes("rule.md"), Vec::<(String, i64)>::new());

    // Still down: the file is in the spool already, so nothing is added
    home.save(&dead, &tree.token);
    assert_eq!(home.spooled(), 1);

    home.save(&tree.base, &tree.token);
    assert_eq!(home.spooled(), 0);
    assert_eq!(
        tree.memory_notes("rule.md"),
        [("vault/projects/alpha/memory/rule.md".to_string(), 1)]
    );
    home.save(&tree.base, &tree.token);
    assert_eq!(tree.memory_notes("rule.md").len(), 1);
}

#[test]
fn a_memory_file_never_overwrites_a_note_someone_else_changed() {
    let tree = tree();
    let file = |text: &str, rev: Value, key: &str| {
        json!({
            "project": "alpha", "dir": MEMORY_DIR, "name": "rule.md",
            "text": format!("---\nname: rule\n---\n\n{text}\n"),
            "rev": rev, "idempotency_key": key
        })
    };
    let note = tree.vault.join("projects/alpha/memory/rule.md");

    let landed = tree.post("/api/memory", file("first words", Value::Null, "m1"));
    assert_eq!(landed["rev"], json!(1), "{landed}");
    let edited = tree.post(
        "/api/edit",
        json!({
            "id": landed["id"], "rev": 1, "body": "The owner's words\n", "force": true,
            "agent": "owner", "session": "s1", "idempotency_key": "e1"
        }),
    );
    assert_eq!(edited["rev"], json!(2), "{edited}");

    // The file last landed at rev 1, and the owner wrote rev 2
    let stale = tree.post("/api/memory", file("second words", json!(1), "m2"));
    assert_eq!(stale["status"], json!("conflict"), "{stale}");
    // With no rev, the source the edit wrote shows that someone else changed the note
    let unknown = tree.post("/api/memory", file("third words", Value::Null, "m3"));
    assert_eq!(unknown["status"], json!("conflict"), "{unknown}");

    let text = read(&note);
    assert!(text.contains("The owner's words"), "{text}");
    assert!(!text.contains("second words"), "{text}");
    let parked: Vec<String> = fs::read_dir(tree.vault.join("inbox"))
        .unwrap()
        .flatten()
        .map(|file| read(&file.path()))
        .collect();
    assert!(
        parked.iter().any(|text| text.contains("second words")),
        "{parked:?}"
    );
    assert!(
        parked.iter().any(|text| text.contains("third words")),
        "{parked:?}"
    );
}
