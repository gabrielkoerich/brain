//! `brain source` with no server: the owner adds a folder, an ingest indexes it, and remove drops its docs

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use brain::config;
use brain::serve::http;
use brain::store::db::Writer;
use brain::upkeep::ingest;
use rusqlite::Connection;
use tempfile::{TempDir, tempdir};

/// How long one CLI command may run before the test kills it and fails
const CLI_WAIT: Duration = Duration::from_secs(60);

struct Tree {
    _dir: TempDir,
    root: PathBuf,
    config_path: PathBuf,
}

impl Tree {
    fn new() -> Self {
        let dir = tempdir().unwrap();
        // The CLI resolves the folder, and a macOS temp folder sits behind a symlink
        let root = fs::canonicalize(dir.path()).unwrap();
        let vault = root.join("vault");
        let data = root.join("data");
        fs::create_dir_all(vault.join("notes")).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(root.join("My Notes/deep")).unwrap();
        fs::write(vault.join("notes/a.md"), "---\ntitle: a\n---\n\nhello\n").unwrap();
        fs::write(root.join("My Notes/one.md"), "# One\n\nfirst\n").unwrap();
        fs::write(root.join("My Notes/deep/two.md"), "# Two\n\nsecond\n").unwrap();
        let config_path = root.join("brain.toml");
        fs::write(
            &config_path,
            format!(
                "# Mine\nvault = \"{vault}\"\ndata_dir = \"{data}\"\n\n[[sources]]\nname = \"vault\"\npath = \"{vault}\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n\n# Nothing at night\n[nightly]\ndecay = \"off\"\nconsolidate = \"off\"\n",
                vault = vault.display(),
                data = data.display(),
            ),
        )
        .unwrap();
        Self {
            _dir: dir,
            root,
            config_path,
        }
    }

    /// The CLI with this tree's config. Returns whether it passed, with stdout and stderr
    fn brain(&self, args: &[&str]) -> (bool, String) {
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
        let mut out = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        (status.success(), out)
    }

    fn docs(&self, source: &str) -> i64 {
        let conn = Connection::open(self.root.join("data/index.db")).unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM docs WHERE path LIKE ?1",
            [format!("{source}/%")],
            |row| row.get(0),
        )
        .unwrap()
    }
}

fn text(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

#[test]
fn a_folder_is_added_indexed_listed_and_removed_with_its_docs() {
    let tree = Tree::new();
    let before = text(&tree.config_path);

    let (ok, out) = tree.brain(&["source", "add", "My Notes"]);
    assert!(ok, "{out}");
    assert!(out.contains("added source my-notes"), "{out}");
    assert!(out.contains("brain is not running"), "{out}");
    let added = text(&tree.config_path);
    assert!(added.starts_with(before.trim_end()), "{added}");

    let config = config::load(&tree.config_path).unwrap();
    let source = config.source("my-notes").unwrap();
    assert_eq!(source.path, tree.root.join("My Notes"));
    assert!(source.read_only);

    ingest::run(&config).unwrap();
    assert_eq!(tree.docs("my-notes"), 2);
    assert_eq!(tree.docs("vault"), 1);

    let (ok, out) = tree.brain(&["source", "list"]);
    assert!(ok, "{out}");
    assert!(out.contains("my-notes"), "{out}");
    assert!(out.contains("My Notes"), "{out}");

    let (ok, out) = tree.brain(&["source", "add", "My Notes", "--name", "again"]);
    assert!(!ok, "{out}");
    assert!(out.contains("already indexed as source my-notes"), "{out}");
    assert_eq!(text(&tree.config_path), added);

    let (ok, out) = tree.brain(&["source", "remove", "my-notes"]);
    assert!(ok, "{out}");
    assert!(out.contains("deleted 2 docs"), "{out}");
    assert_eq!(text(&tree.config_path), before);
    assert_eq!(tree.docs("my-notes"), 0);
    assert_eq!(tree.docs("vault"), 1);
    assert!(tree.root.join("My Notes/deep/two.md").exists());
}

#[test]
fn add_refuses_a_missing_folder_and_a_missing_config() {
    let tree = Tree::new();
    let before = text(&tree.config_path);

    let (ok, out) = tree.brain(&["source", "add", "nowhere"]);
    assert!(!ok, "{out}");
    assert!(out.contains("no folder at nowhere"), "{out}");

    let (ok, out) = tree.brain(&["source", "add", "vault/notes"]);
    assert!(!ok, "{out}");
    assert!(out.contains("overlaps source vault"), "{out}");

    let (ok, out) = tree.brain(&["source", "remove", "vault"]);
    assert!(!ok, "{out}");
    assert!(out.contains("is the vault"), "{out}");
    assert_eq!(text(&tree.config_path), before);

    fs::remove_file(&tree.config_path).unwrap();
    let (ok, out) = tree.brain(&["source", "add", "My Notes"]);
    assert!(!ok, "{out}");
    assert!(out.contains("Run `brain start` first"), "{out}");
}

#[test]
fn beside_a_server_brain_did_not_install_it_edits_the_file_and_says_to_restart() {
    let tree = Tree::new();
    let config = config::load(&tree.config_path).unwrap();
    ingest::run(&config).unwrap();
    let writer = Writer::open(&config).unwrap();
    let _server = http::spawn(
        config,
        writer,
        &tree.root.join("acl.toml"),
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();

    let (ok, out) = tree.brain(&["source", "add", "My Notes", "--scope", "personal"]);
    assert!(ok, "{out}");
    assert!(out.contains("restart `brain serve` to index it"), "{out}");
    let config = config::load(&tree.config_path).unwrap();
    assert_eq!(
        config.source("my-notes").unwrap().scope,
        config::Scope::Personal
    );

    let (ok, out) = tree.brain(&["source", "remove", "my-notes"]);
    assert!(ok, "{out}");
    assert!(out.contains("brain forget-source my-notes"), "{out}");
    assert!(
        config::load(&tree.config_path)
            .unwrap()
            .source("my-notes")
            .is_none()
    );
}

#[test]
fn a_server_that_is_still_starting_is_not_read_as_no_server() {
    let tree = Tree::new();
    let config = config::load(&tree.config_path).unwrap();
    ingest::run(&config).unwrap();
    // The writer is held and nothing answers yet, as in the first seconds of `brain serve`
    let writer = Writer::open(&config).unwrap();

    thread::scope(|scope| {
        let cli = scope.spawn(|| tree.brain(&["source", "add", "My Notes"]));
        thread::sleep(Duration::from_secs(2));
        let _server = http::spawn(
            config,
            writer,
            &tree.root.join("acl.toml"),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();

        let (ok, out) = cli.join().unwrap();
        assert!(ok, "{out}");
        assert!(!out.contains("brain is not running"), "{out}");
        assert!(out.contains("restart `brain serve` to index it"), "{out}");
    });
}

#[test]
fn remove_beside_a_job_that_holds_the_index_names_forget_source_and_passes() {
    let tree = Tree::new();
    let (ok, out) = tree.brain(&["source", "add", "My Notes"]);
    assert!(ok, "{out}");
    let config = config::load(&tree.config_path).unwrap();
    ingest::run(&config).unwrap();
    // A job such as ingest holds the writer, and no server ever answers
    let _writer = Writer::open(&config).unwrap();

    let (ok, out) = tree.brain(&["source", "remove", "my-notes"]);
    assert!(ok, "{out}");
    assert!(out.contains("brain forget-source my-notes"), "{out}");
    assert!(
        config::load(&tree.config_path)
            .unwrap()
            .source("my-notes")
            .is_none()
    );
    assert_eq!(tree.docs("my-notes"), 2);
}

#[test]
fn an_obsidian_vault_gets_its_link_and_its_daily_notes() {
    let tree = Tree::new();
    let vault = tree.root.join("My Notes");
    fs::create_dir_all(vault.join(".obsidian")).unwrap();
    fs::create_dir_all(vault.join("Journal")).unwrap();
    fs::write(
        vault.join(".obsidian/daily-notes.json"),
        r#"{"folder": "Journal", "format": "YYYY-MM-DD"}"#,
    )
    .unwrap();

    let (ok, out) = tree.brain(&["source", "add", "My Notes"]);
    assert!(ok, "{out}");
    assert!(out.contains("it is an Obsidian vault"), "{out}");
    assert!(out.contains("Add it with --writable"), "{out}");
    let config = config::load(&tree.config_path).unwrap();
    assert_eq!(
        config.source("my-notes").unwrap().url_template.as_deref(),
        Some("obsidian://open?vault=My%20Notes&file={url_value}")
    );
    assert_eq!(config.daily, config::Daily::default());

    let (ok, out) = tree.brain(&["source", "remove", "my-notes"]);
    assert!(ok, "{out}");
    let (ok, out) = tree.brain(&["source", "add", "My Notes", "--writable"]);
    assert!(ok, "{out}");
    assert!(
        out.contains("[daily] now names its daily notes, my-notes/Journal/YYYY-MM-DD.md"),
        "{out}"
    );
    let config = config::load(&tree.config_path).unwrap();
    assert!(config.source("my-notes").unwrap().ui_writable);
    assert_eq!(config.daily.folder, "my-notes/Journal");
    assert_eq!(config.daily.format, "YYYY-MM-DD.md");

    // The settings folder is never indexed, also when it holds a note
    fs::write(vault.join(".obsidian/readme.md"), "# Settings\n").unwrap();
    ingest::run(&config).unwrap();
    assert_eq!(tree.docs("my-notes"), 2);
}

#[test]
fn a_glob_that_leaves_the_daily_notes_out_gets_no_daily_table() {
    let tree = Tree::new();
    let vault = tree.root.join("My Notes");
    fs::create_dir_all(vault.join(".obsidian")).unwrap();
    fs::write(
        vault.join(".obsidian/daily-notes.json"),
        r#"{"folder": "Journal"}"#,
    )
    .unwrap();

    let (ok, out) = tree.brain(&["source", "add", "My Notes", "--writable", "--glob", "*.md"]);
    assert!(ok, "{out}");
    assert!(
        out.contains("leaves out its daily notes in Journal"),
        "{out}"
    );
    assert_eq!(
        config::load(&tree.config_path).unwrap().daily,
        config::Daily::default()
    );
}
