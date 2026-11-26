//! Token management beside a running server, through the CLI the owner runs

use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use brain::config::Config;
use brain::store::db::Writer;
use brain::{config, serve::http, upkeep::ingest};
use rusqlite::Connection;
use serde_json::Value;

/// How long one CLI command may run before the test kills it and fails
const CLI_WAIT: Duration = Duration::from_secs(60);

struct Tree {
    _dir: tempfile::TempDir,
    root: PathBuf,
    config_path: PathBuf,
    config: Config,
}

impl Tree {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let vault = root.join("vault");
        let data = root.join("data");
        fs::create_dir_all(vault.join("notes")).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        fs::write(vault.join("notes/a.md"), "---\ntitle: a\n---\n\nhello\n").unwrap();
        let config_path = root.join("brain.toml");
        fs::write(
            &config_path,
            format!(
                "vault = \"{vault}\"\ndata_dir = \"{data}\"\n\n[[sources]]\nname = \"vault\"\npath = \"{vault}\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n\n[nightly]\ndecay = \"off\"\nconsolidate = \"off\"\n",
                vault = vault.display(),
                data = data.display(),
            ),
        )
        .unwrap();
        fs::write(
            root.join("acl.toml"),
            "[client.laptop]\ngrants = [{ scope = \"global\", perm = \"read\" }]\n",
        )
        .unwrap();
        let config = config::load(&config_path).unwrap();
        Self {
            _dir: dir,
            root,
            config_path,
            config,
        }
    }

    /// The CLI with this tree's config and no server URL. It fails the test past `CLI_WAIT`
    fn brain(&self, args: &[&str]) -> String {
        let mut child = Command::new(env!("CARGO_BIN_EXE_brain"))
            .arg("--config")
            .arg(&self.config_path)
            .args(args)
            .current_dir(&self.root)
            .env_remove("BRAIN_URL")
            .env_remove("BRAIN_TOKEN")
            .env_remove("XDG_CONFIG_HOME")
            .env("HOME", self.root.join("home"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + CLI_WAIT;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }

            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("brain {} ran past {CLI_WAIT:?}", args.join(" "));
            }

            thread::sleep(Duration::from_millis(20));
        };
        let (mut stdout, mut stderr) = (String::new(), String::new());
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut stdout)
            .unwrap();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        assert!(status.success(), "brain {}: {stderr}", args.join(" "));
        stdout
    }

    fn sql(&self, sql: &str) {
        Connection::open(self.config.index_db())
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }
}

fn whoami(base: &str, token: &str) -> u16 {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .into();
    agent
        .get(format!("{base}/api/whoami"))
        .header("authorization", &format!("Bearer {token}"))
        .call()
        .unwrap()
        .status()
        .as_u16()
}

fn serve(tree: &Tree) -> http::Server {
    ingest::run(&tree.config).unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    http::spawn(
        tree.config.clone(),
        writer,
        &tree.root.join("acl.toml"),
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap()
}

fn tokens(tree: &Tree) -> Vec<Value> {
    let out = tree.brain(&["token", "list", "--json"]);
    serde_json::from_str::<Value>(&out)
        .unwrap()
        .as_array()
        .unwrap()
        .clone()
}

fn token_added(tree: &Tree, args: &[&str]) -> String {
    let out = tree.brain(args);
    let token = out.trim().to_string();
    assert!(token.starts_with("brain_"), "{out}");
    token
}

#[test]
fn a_token_revoked_beside_a_running_server_is_refused_at_once() {
    let tree = Tree::new();
    let server = serve(&tree);
    let base = server.base();
    let token = token_added(&tree, &["token", "add", "laptop"]);
    assert_eq!(whoami(&base, &token), 200);

    let out = tree.brain(&["token", "revoke", "laptop"]);
    assert_eq!(out, "revoked the token of laptop\n");
    assert_eq!(whoami(&base, &token), 401);
    assert_eq!(tokens(&tree), Vec::<Value>::new());
}

#[test]
fn an_expired_token_is_refused_by_a_running_server() {
    let tree = Tree::new();
    let server = serve(&tree);
    let base = server.base();
    let token = token_added(&tree, &["token", "add", "laptop", "--expires", "1h"]);
    assert_eq!(whoami(&base, &token), 200);
    let listed = tokens(&tree);
    assert_eq!(listed[0]["expired"], false);
    assert!(listed[0]["expires"].is_string(), "{listed:?}");

    // The hour passes
    tree.sql("UPDATE tokens SET expires = datetime('now', '-1 seconds')");
    assert_eq!(whoami(&base, &token), 401);
    assert_eq!(tokens(&tree)[0]["expired"], true);
    let text = tree.brain(&["token", "list"]);
    assert!(text.contains("(expired)"), "{text}");
}

#[test]
fn a_request_records_the_day_a_token_was_last_used() {
    let tree = Tree::new();
    let server = serve(&tree);
    let token = token_added(&tree, &["token", "add", "laptop"]);
    assert_eq!(tokens(&tree)[0]["last_used"], Value::Null);
    assert!(tree.brain(&["token", "list"]).contains("never"));

    assert_eq!(whoami(&server.base(), &token), 200);
    let today: String = Connection::open(tree.config.index_db())
        .unwrap()
        .query_row("SELECT date('now')", [], |row| row.get(0))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while tokens(&tree)[0]["last_used"] != today.as_str() {
        assert!(Instant::now() < deadline, "the last use never landed");
        thread::sleep(Duration::from_millis(50));
    }
    let listed = tree.brain(&["token", "list"]);
    assert!(!listed.contains(&token), "{listed}");
}
