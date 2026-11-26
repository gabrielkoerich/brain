//! The CLI on the host of a running server, with no `BRAIN_URL` and no token, as in the container

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use brain::store::db::Writer;
use brain::{config, serve::http, upkeep::ingest};

const WAIT: Duration = Duration::from_secs(20);

struct Tree {
    _dir: tempfile::TempDir,
    root: PathBuf,
    config_path: PathBuf,
}

impl Tree {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let vault = root.join("vault");
        let data = root.join("data");
        fs::create_dir_all(vault.join("global")).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(root.join("cwd")).unwrap();
        fs::write(
            vault.join("global/seed.md"),
            "---\ntitle: seed\n---\n\nseedword in the vault\n",
        )
        .unwrap();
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
        fs::write(
            root.join("acl.toml"),
            "[client.owner]\ngrants = [{ scope = \"*\", perm = \"admin\" }]\n",
        )
        .unwrap();
        Self {
            _dir: dir,
            root,
            config_path,
        }
    }

    /// The CLI with no server URL, no token and no saved credentials, its config from `config`
    fn brain(&self, config: Config<'_>, args: &[&str]) -> Output {
        let out = self.run(config, args);
        assert!(
            out.status.success(),
            "brain {args:?}\nstdout {}\nstderr {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    /// Like `brain`, with no terminal on stdin, and the caller checks the exit
    fn run(&self, config: Config<'_>, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_brain"));
        match config {
            Config::Flag => {
                cmd.arg("--config").arg(&self.config_path);
                cmd.env_remove("BRAIN_CONFIG");
            }
            Config::Env => {
                cmd.env("BRAIN_CONFIG", &self.config_path);
            }
            Config::FlagOverEnv(env) => {
                cmd.arg("--config").arg(&self.config_path);
                cmd.env("BRAIN_CONFIG", env);
            }
        }
        cmd.args(args)
            // No brain.toml here, so only the flag or BRAIN_CONFIG finds the config
            .current_dir(self.root.join("cwd"))
            .env_remove("BRAIN_URL")
            .env_remove("BRAIN_TOKEN")
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("BRAIN_STATE_DIR", self.root.join("state"))
            .stdin(Stdio::null());
        cmd.output().unwrap()
    }
}

/// Where the CLI under test reads its config path from
#[derive(Clone, Copy)]
enum Config<'a> {
    Flag,
    Env,
    FlagOverEnv(&'a str),
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Waits for the server's writer to log a query, since the log is queued
fn logged(index: &Path, query: &str) -> bool {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        let conn = rusqlite::Connection::open(index).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM queries WHERE query = ?1",
                [query],
                |row| row.get(0),
            )
            .unwrap();
        if count > 0 {
            return true;
        }

        thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn writes_and_reads_beside_a_server_go_through_it_with_no_url_or_token() {
    let tree = Tree::new();
    let config = config::load(&tree.config_path).unwrap();
    ingest::run(&config).unwrap();
    let writer = Writer::open(&config).unwrap();
    let _server = http::spawn(
        config.clone(),
        writer,
        &tree.root.join("acl.toml"),
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();

    let out = tree.brain(
        Config::Env,
        &[
            "remember",
            "--name",
            "beside",
            "--scope",
            "global",
            "--body",
            "besideword from the CLI\n",
            "--idempotency-key",
            "beside-1",
        ],
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("running on the server at"),
        "{out:?}"
    );
    let written: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let id = written["id"].as_str().unwrap().to_string();
    assert!(config.vault.join("global/beside.md").is_file());

    let out = tree.brain(Config::Flag, &["capture", "--inbox", "captureword beside"]);
    let captured = stdout(&out);
    assert!(config.vault.join(captured.trim()).is_file(), "{captured}");

    // The server logs the query, which a local read-only search cannot do
    let out = tree.brain(Config::Flag, &["search", "besideword", "--json"]);
    assert!(stdout(&out).contains("global/beside.md"), "{out:?}");
    assert!(logged(&config.index_db(), "besideword"));

    let out = tree.brain(Config::Flag, &["get", &id, "--json"]);
    assert!(stdout(&out).contains("besideword"), "{out:?}");
    assert!(logged(&config.index_db(), &id));

    tree.brain(Config::Flag, &["context", "--project", "demo"]);
    assert!(logged(&config.index_db(), "context"));
}

#[test]
fn the_config_flag_wins_over_brain_config() {
    let tree = Tree::new();
    let missing = tree.root.join("missing.toml");
    let out = tree.brain(
        Config::FlagOverEnv(missing.to_str().unwrap()),
        &[
            "remember",
            "--name",
            "flag",
            "--scope",
            "global",
            "--body",
            "flagword\n",
        ],
    );
    let written: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert!(written["id"].is_string(), "{written}");
    assert!(tree.root.join("vault/global/flag.md").is_file());
}

#[test]
fn a_purge_beside_a_server_goes_through_it_and_asks_first() {
    let tree = Tree::new();
    let config = config::load(&tree.config_path).unwrap();
    let file = config.vault.join("global/gone.md");
    fs::write(&file, "---\ntitle: gone\n---\n\npurgeword only here\n").unwrap();
    ingest::run(&config).unwrap();
    let writer = Writer::open(&config).unwrap();
    let _server = http::spawn(
        config,
        writer,
        &tree.root.join("acl.toml"),
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();

    let out = tree.run(Config::Flag, &["purge", "vault/global/gone.md"]);
    assert!(!out.status.success(), "{out:?}");
    assert!(
        stdout(&out).contains("chunks"),
        "it shows the plan first: {out:?}"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--yes"),
        "{out:?}"
    );
    assert!(file.is_file(), "no terminal and no --yes purges nothing");

    let out = tree.brain(Config::Flag, &["purge", "vault/global/gone.md", "--yes"]);
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("running on the server at"),
        "{out:?}"
    );
    let text = stdout(&out);
    assert!(text.contains("purged index:"), "{text}");
    assert!(text.contains("A client that already read it"), "{text}");
    assert!(!file.exists());

    let out = tree.brain(Config::Flag, &["search", "purgeword", "--json"]);
    assert!(!stdout(&out).contains("global/gone.md"), "{out:?}");
}
