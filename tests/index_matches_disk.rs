use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use brain::config::{self, Config};
use brain::store::db::Writer;
use brain::store::index::Tail;
use brain::upkeep::ingest;
use brain::vault::session::{self, Push};
use rusqlite::{Connection, OpenFlags};

const NOTES: usize = 30;
const VAULT: usize = 20;
const SESSIONS: usize = 40;

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    config: Config,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        for name in ["vault", "data", "notes"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        let config = config::parse(&format!(
            r#"
vault = "{0}/vault"
data_dir = "{0}/data"
[[sources]]
name = "vault"
path = "{0}/vault"
glob = "**/*.md"
scope = "global"
read_only = false
[[sources]]
name = "notes"
path = "{0}/notes"
glob = "**/*.md"
scope = "personal"
read_only = true
"#,
            root.display()
        ))
        .unwrap();
        Self {
            _dir: dir,
            root,
            config,
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn note(n: usize) -> String {
    format!("# Note {n}\n\nword{n} and [[other {n}]]\n")
}

fn push(agent: &str, id: &str, text: &str, append: Option<String>) -> Push {
    Push {
        agent: agent.to_string(),
        id: id.to_string(),
        hash: format!("h-{}", text.len()),
        mtime: 1,
        ignore: false,
        text: Some(text.to_string()),
        started: Some("2026-11-03T10:00:00Z".to_string()),
        rules: Vec::new(),
        append: append.is_some(),
        prev_hash: append,
    }
}

/// `.md` files under `root` that a source indexes: not hidden, at any depth
fn files_on_disk(root: &Path) -> usize {
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    let mut count = 0;
    for entry in entries {
        let entry = entry.unwrap();
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            count += files_on_disk(&path);
        } else if path.extension().is_some_and(|ext| ext == "md") {
            count += 1;
        }
    }
    count
}

/// Rows per source name across both databases
fn rows(config: &Config) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for db in [config.index_db(), config.personal_db()] {
        let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let mut stmt = conn.prepare("SELECT path FROM docs").unwrap();
        for path in stmt.query_map([], |row| row.get::<_, String>(0)).unwrap() {
            let path = path.unwrap();
            let source = path.split('/').next().unwrap().to_string();
            *counts.entry(source).or_insert(0) += 1;
        }
    }
    counts
}

/// The invariant: every indexed source has exactly one row per file it holds on disk
fn assert_index_matches_disk(fx: &Fixture, step: &str) {
    let indexed = rows(&fx.config);
    for source in fx.config.indexed_sources() {
        let on_disk = files_on_disk(&source.path);
        let held = indexed.get(&source.name).copied().unwrap_or(0);
        assert_eq!(
            held, on_disk,
            "after {step}: source {} has {held} rows for {on_disk} files",
            source.name
        );
    }
}

fn seed(fx: &Fixture, writer: &Writer) {
    for n in 0..VAULT {
        write(&fx.path(&format!("vault/v{n}.md")), &note(n));
    }
    for n in 0..NOTES {
        write(&fx.path(&format!("notes/dir{}/n{n}.md", n % 3)), &note(n));
    }
    for n in 0..SESSIONS {
        let text = format!("# Session {n}\n\n## user\n\nquestion {n}\n");
        session::receive(
            &fx.config,
            writer,
            push("claude", &format!("s{n}"), &text, None),
        )
        .unwrap();
    }
}

#[test]
fn every_write_path_keeps_one_row_per_file_on_disk() {
    let fx = Fixture::new();
    let writer = Writer::open(&fx.config).unwrap();
    seed(&fx, &writer);
    ingest::ingest(&fx.config, &writer).unwrap();
    assert_index_matches_disk(&fx, "the first full pass");

    // A folder event: files added and removed under one folder
    let dir = fx.path("notes/dir1");
    write(&dir.join("added.md"), &note(100));
    fs::remove_file(dir.join("n1.md")).unwrap();
    ingest::ingest_paths(&fx.config, &writer, &[dir]).unwrap();
    assert_index_matches_disk(&fx, "a folder event");

    // A session grows by an append that names the end it continues
    let stored = fx.config.raw_dir().join("claude/2026-11/s0.md");
    let prev = Tail::of(&fs::read(&stored).unwrap()).to_string();
    let more = "\n## assistant\n\nanswer 0\n";
    session::receive(&fx.config, &writer, push("claude", "s0", more, Some(prev))).unwrap();
    assert!(fs::read_to_string(&stored).unwrap().ends_with(more));
    ingest::ingest(&fx.config, &writer).unwrap();
    assert_index_matches_disk(&fx, "a session append");

    // A source and the session archive whose roots hold nothing keep their rows
    let before = rows(&fx.config);
    for (root, away) in [
        (fx.path("notes"), fx.path("notes.away")),
        (fx.config.raw_dir(), fx.path("raw.away")),
    ] {
        fs::rename(&root, &away).unwrap();
        fs::create_dir(&root).unwrap();
    }
    ingest::ingest(&fx.config, &writer).unwrap();
    assert_eq!(
        rows(&fx.config),
        before,
        "a full pass that could not walk a root deleted its rows"
    );
    for (root, away) in [
        (fx.path("notes"), fx.path("notes.away")),
        (fx.config.raw_dir(), fx.path("raw.away")),
    ] {
        fs::remove_dir(&root).unwrap();
        fs::rename(&away, &root).unwrap();
    }
    ingest::ingest(&fx.config, &writer).unwrap();
    assert_index_matches_disk(&fx, "the roots coming back");

    // A restart: a new writer and the full pass a server runs at start
    drop(writer);
    let writer = Writer::open(&fx.config).unwrap();
    ingest::ingest(&fx.config, &writer).unwrap();
    assert_index_matches_disk(&fx, "a restart");

    // A file removed from disk loses its row, and nothing else does
    fs::remove_file(fx.path("vault/v0.md")).unwrap();
    ingest::ingest(&fx.config, &writer).unwrap();
    assert_index_matches_disk(&fx, "a removed file");
    assert_eq!(rows(&fx.config)["sessions"], SESSIONS);
}
