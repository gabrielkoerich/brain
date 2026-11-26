use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use brain::config::Config;
use brain::read::search;
use brain::store::db::Writer;
use brain::store::filters::Filters;
use brain::{config, store::jobs};
use rusqlite::{Connection, OpenFlags};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/index");
const MIGRATIONS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/migrations");

fn versions(dir: &str, strip: impl Fn(&str) -> Option<&str>) -> Vec<i32> {
    let mut found: Vec<i32> = fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            strip(&name)?.parse().ok()
        })
        .collect();
    found.sort_unstable();
    found
}

fn fixture_versions() -> Vec<i32> {
    versions(FIXTURES, |name| name.strip_prefix('v'))
}

fn latest_schema() -> i32 {
    *versions(MIGRATIONS, |name| name.strip_suffix(".sql"))
        .last()
        .unwrap()
}

fn read_only(path: &Path) -> Connection {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap()
}

fn tables(conn: &Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
             AND name NOT LIKE '%\\_data' ESCAPE '\\' AND name NOT LIKE '%\\_idx' ESCAPE '\\' \
             AND name NOT LIKE '%\\_content' ESCAPE '\\' AND name NOT LIKE '%\\_docsize' ESCAPE '\\' \
             AND name NOT LIKE '%\\_config' ESCAPE '\\' ORDER BY name",
        )
        .unwrap();
    stmt.query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM \"{table}\""), [], |row| {
        row.get(0)
    })
    .unwrap()
}

/// Version, schema text and the row count of every table
fn snapshot(path: &Path) -> (i32, Vec<String>, BTreeMap<String, i64>) {
    let conn = read_only(path);
    let version = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    let mut stmt = conn
        .prepare("SELECT sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY name")
        .unwrap();
    let schema = stmt
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let counts = tables(&conn)
        .into_iter()
        .map(|table| {
            let n = count(&conn, &table);
            (table, n)
        })
        .collect();
    (version, schema, counts)
}

fn hit_paths(config: &Config, query: &str, scope: Option<&str>) -> Vec<String> {
    let filters = Filters {
        scope: scope.map(str::to_string),
        rerank: false,
        ..Filters::default()
    };
    search::search(config, query, &filters)
        .unwrap()
        .hits
        .into_iter()
        .map(|hit| hit.path)
        .collect()
}

fn upgrade(version: i32, latest: i32) {
    let source = PathBuf::from(FIXTURES).join(format!("v{version}"));
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir_all(&data).unwrap();
    for name in ["index.db", "personal.db"] {
        fs::copy(source.join(name), data.join(name)).unwrap();
    }
    let index = data.join("index.db");
    let personal = data.join("personal.db");

    let before: Vec<_> = [&index, &personal]
        .into_iter()
        .map(|path| {
            let conn = read_only(path);
            assert_eq!(
                conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))
                    .unwrap(),
                version,
                "fixture v{version} holds another schema"
            );
            ["docs", "chunks", "vectors"].map(|table| count(&conn, table))
        })
        .collect();
    assert!(
        before[0][0] > 0 && before[0][1] > 0,
        "v{version} index is empty"
    );
    assert!(before[0][2] > 0, "v{version} index holds no vectors");
    assert!(before[1][0] > 0, "v{version} personal.db is empty");

    let vault = dir.path().join("vault");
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

    drop(Writer::open(&config).unwrap());
    let upgraded = (snapshot(&index), snapshot(&personal));
    assert_eq!(upgraded.0.0, latest, "v{version} index");
    assert_eq!(upgraded.1.0, latest, "v{version} personal.db");
    for (path, expected) in [(&index, &before[0]), (&personal, &before[1])] {
        let conn = read_only(path);
        let after = ["docs", "chunks", "vectors"].map(|table| count(&conn, table));
        assert_eq!(&after, expected, "v{version} {}", path.display());
    }

    drop(Writer::open(&config).unwrap());
    assert_eq!(
        (snapshot(&index), snapshot(&personal)),
        upgraded,
        "v{version} changed on a second open"
    );

    let conn = read_only(&index);
    jobs::index_counts(&conn).unwrap();

    let rollback = hit_paths(&config, "zebrafinch", None);
    assert!(
        rollback.iter().any(|path| path.ends_with("rollback.md")),
        "v{version} keyword search: {rollback:?}"
    );
    let partial = hit_paths(&config, "quokka", None);
    assert!(
        partial.iter().any(|path| path.ends_with("search.md")),
        "v{version} partial word search: {partial:?}"
    );
    let diary = hit_paths(&config, "wombatjam", Some("personal"));
    assert!(
        diary.iter().any(|path| path.ends_with("diary.md")),
        "v{version} personal search: {diary:?}"
    );
    assert!(
        hit_paths(&config, "wombatjam", Some("global")).is_empty(),
        "v{version} personal note leaked into the global scope"
    );
}

#[test]
fn every_fixture_index_upgrades_without_losing_data() {
    let latest = latest_schema();
    let found = fixture_versions();
    assert!(found.len() >= 2, "fixtures: {found:?}");
    for version in found {
        upgrade(version, latest);
    }
}

#[test]
fn a_new_migration_comes_with_the_fixture_of_the_release_before_it() {
    let latest = latest_schema();
    let newest = *fixture_versions().last().unwrap();
    assert!(
        newest + 1 >= latest,
        "migrations/ holds schema {latest} but the newest fixture index is v{newest}. \
         Commit the fixture of the release before this migration: \
         `just fixture-index <commit>`, where <commit> is the last release at schema {} \
         (it writes tests/fixtures/index/v{})",
        latest - 1,
        latest - 1,
    );
}

/// The FTS check against `chunks`, which only holds when no session chunk is left
fn fts_problems(path: &Path) -> Vec<String> {
    let conn = Connection::open(path).unwrap();
    ["chunks_fts", "chunks_tri"]
        .into_iter()
        .filter_map(|table| {
            let check =
                format!("INSERT INTO {table} ({table}, rank) VALUES ('integrity-check', 1)");
            conn.execute(&check, [])
                .err()
                .map(|err| format!("{table}: {err}"))
        })
        .collect()
}

/// A session saved, sent again with new text, then pruned, the way the triggers see it
fn session_lifecycle(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "INSERT INTO docs (path, hash, rev, title, type, scope, status) \
         VALUES ('sessions/claude/s1.md', 'h', 1, 'S', 'session', 'global', 'active'); \
         INSERT INTO chunks (doc_id, ordinal, text) VALUES (last_insert_rowid(), 0, 'qqzzxxjj'); \
         DELETE FROM chunks WHERE text = 'qqzzxxjj'; \
         INSERT INTO chunks (doc_id, ordinal, text) \
         SELECT id, 0, 'kkvvwwyy' FROM docs WHERE path = 'sessions/claude/s1.md'; \
         DELETE FROM docs WHERE path = 'sessions/claude/s1.md';",
    )
    .unwrap();
}

/// Error 267 in production: v9 triggers deleted session chunks from a trigram index that never had them
#[test]
fn the_upgrade_rebuilds_a_trigram_index_the_session_triggers_broke() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir_all(&data).unwrap();
    for name in ["index.db", "personal.db"] {
        fs::copy(
            PathBuf::from(FIXTURES).join("v9").join(name),
            data.join(name),
        )
        .unwrap();
    }
    let index = data.join("index.db");
    assert_eq!(fts_problems(&index), Vec::<String>::new(), "fixture");
    session_lifecycle(&index);
    assert!(
        !fts_problems(&index).is_empty(),
        "v9 triggers left it whole"
    );
    // The code production logged: 267 is SQLITE_CORRUPT_VTAB, a malformed FTS5 table
    let err = Connection::open(&index)
        .unwrap()
        .execute(
            "INSERT INTO chunks_tri (chunks_tri, rank) VALUES ('integrity-check', 1)",
            [],
        )
        .unwrap_err();
    assert_eq!(
        err.sqlite_error().map(|err| err.extended_code),
        Some(267),
        "{err}"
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
        vault = dir.path().join("vault").display(),
        data = data.display(),
    ))
    .unwrap();
    drop(Writer::open(&config).unwrap());
    assert_eq!(
        fts_problems(&index),
        Vec::<String>::new(),
        "after the upgrade"
    );
    session_lifecycle(&index);
    assert_eq!(
        fts_problems(&index),
        Vec::<String>::new(),
        "with the new triggers"
    );
}
