use std::collections::BTreeMap;

use anyhow::Result;
use rusqlite::Connection;

use crate::config::{Config, SESSIONS};
use crate::store::acl::Access;
use crate::store::sqlite::open_reader;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub name: String,
    pub path: String,
    pub title: String,
    /// Set on a file, the id the note page opens
    pub id: Option<String>,
    /// Notes under a folder, 1 for a file
    pub count: usize,
    /// Set on a folder that is open
    pub children: Option<Vec<Node>>,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        self.id.is_none()
    }
}

/// One tree level per source, with the folders along `open` expanded. A source or folder the
/// viewer's grants leave empty is not listed
pub fn build(config: &Config, access: &Access, open: &str) -> Result<Vec<Node>> {
    let open = open.trim_matches('/');
    let mut roots = Vec::new();
    for source in &config.sources {
        if source.name == SESSIONS {
            continue;
        }
        let count = count_under(config, access, &source.name)?;
        if count == 0 {
            continue;
        }
        roots.push(Node {
            name: source.name.clone(),
            path: source.name.clone(),
            title: String::new(),
            id: None,
            count,
            children: None,
        });
    }
    expand(config, access, &mut roots, open)?;
    Ok(roots)
}

fn expand(config: &Config, access: &Access, level: &mut [Node], open: &str) -> Result<()> {
    for node in level.iter_mut() {
        let inside = open == node.path
            || open
                .strip_prefix(node.path.as_str())
                .is_some_and(|rest| rest.starts_with('/'));
        if !node.is_dir() || !inside {
            continue;
        }
        let mut children = children(config, access, &node.path)?;
        expand(config, access, &mut children, open)?;
        node.children = Some(children);
    }
    Ok(())
}

/// Folders first, then files, each sorted by name
pub fn children(config: &Config, access: &Access, dir: &str) -> Result<Vec<Node>> {
    let mut found: BTreeMap<(bool, String), Node> = BTreeMap::new();
    for (db, conn) in open_dbs(config, access)? {
        let (sql, args) = level_sql(dir, access);
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, bool>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        for row in rows {
            let (name, is_dir, count, id, title) = row?;
            let node = found
                .entry((!is_dir, name.to_lowercase()))
                .or_insert_with(|| Node {
                    path: format!("{dir}/{name}"),
                    name,
                    title,
                    id: (!is_dir).then(|| format!("{db}:{id}")),
                    count: 0,
                    children: None,
                });
            node.count += usize::try_from(count)?;
        }
    }
    Ok(found.into_values().collect())
}

/// The tree rows are the docs below `dir`, grouped by the next path segment. The range scan on
/// the unique `path` index keeps this fast, and `0` is the character after `/`
fn level_sql(dir: &str, access: &Access) -> (String, Vec<String>) {
    let (grants, grant_args) = access.sql();
    let sql = format!(
        "SELECT name, is_dir, count(*), min(id), min(title) FROM (
           SELECT d.id AS id, d.title AS title,
             CASE WHEN instr(substr(d.path, ?1), '/') > 0
                  THEN substr(d.path, ?1, instr(substr(d.path, ?1), '/') - 1)
                  ELSE substr(d.path, ?1) END AS name,
             instr(substr(d.path, ?1), '/') > 0 AS is_dir
           FROM docs d WHERE d.path >= ?2 AND d.path < ?3{grants}
         ) GROUP BY name, is_dir"
    );
    let sql = renumber(&sql, 4);
    let mut args = vec![
        (dir.chars().count() + 2).to_string(),
        format!("{dir}/"),
        format!("{dir}0"),
    ];
    args.extend(grant_args);
    (sql, args)
}

/// Numbers each bare `?` from `first`, behind the numbered marks, so the grant args keep their order
pub(crate) fn renumber(sql: &str, first: usize) -> String {
    let mut out = String::with_capacity(sql.len() + 8);
    let mut next = first;
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(c);
        if c == '?' && !chars.peek().is_some_and(char::is_ascii_digit) {
            out.push_str(&next.to_string());
            next += 1;
        }
    }
    out
}

fn count_under(config: &Config, access: &Access, source: &str) -> Result<usize> {
    let (grants, grant_args) = access.sql();
    let sql = renumber(
        &format!("SELECT count(*) FROM docs d WHERE d.path >= ?1 AND d.path < ?2{grants}"),
        3,
    );
    let mut total = 0;
    for (_, conn) in open_dbs(config, access)? {
        let mut args = vec![format!("{source}/"), format!("{source}0")];
        args.extend(grant_args.iter().cloned());
        let n: i64 = conn.query_row(&sql, rusqlite::params_from_iter(args), |r| r.get(0))?;
        total += usize::try_from(n)?;
    }
    Ok(total)
}

pub(crate) fn open_dbs(
    config: &Config,
    access: &Access,
) -> Result<Vec<(&'static str, Connection)>> {
    let mut dbs = Vec::new();
    if access.opens_index() {
        dbs.push(("index", open_reader(&config.index_db())?));
    }
    if access.opens_personal() {
        dbs.push(("personal", open_reader(&config.personal_db())?));
    }
    Ok(dbs)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;
    use crate::serve::ui::Side;
    use crate::store::acl::Acl;
    use crate::{config, serve::ui, upkeep::ingest, vault::daily};

    fn config(dir: &Path) -> Config {
        let vault = dir.join("vault");
        let notes = dir.join("notes");
        let data = dir.join("data");
        fs::create_dir_all(vault.join("global")).unwrap();
        fs::create_dir_all(notes.join("journal")).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(
            vault.join("global/rule.md"),
            "---\ntitle: Rule\nscope: global\n---\n\nbody\n",
        )
        .unwrap();
        fs::write(
            notes.join("journal/2026-10-30-mon.md"),
            "---\ntitle: Monday\nscope: personal\n---\n\nbody\n",
        )
        .unwrap();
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
            [[sources]]
            name = "notes"
            path = "{notes}"
            glob = "**/*.md"
            scope = "personal"
            read_only = true
            "#,
            vault = vault.display(),
            notes = notes.display(),
            data = data.display(),
        ))
        .unwrap();
        ingest::run(&config).unwrap();
        config
    }

    fn add_docs(config: &Config, paths: &[String]) {
        let conn = rusqlite::Connection::open(config.index_db()).unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        for path in paths {
            tx.execute(
                "INSERT INTO docs (path, hash, title, type, scope) VALUES (?, 'h', ?, 'note', 'global')",
                [path, path],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    #[test]
    fn nested_folders_show_their_counts_and_open_on_demand() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        add_docs(
            &config,
            &[
                "vault/a/b/one.md".into(),
                "vault/a/b/two.md".into(),
                "vault/a/b/c/three.md".into(),
                "vault/a/top.md".into(),
            ],
        );
        let roots = build(&config, &Access::all(), "").unwrap();
        let names: Vec<_> = roots.iter().map(|n| (n.name.as_str(), n.count)).collect();
        assert_eq!(names, [("vault", 5), ("notes", 1)]);
        assert!(roots.iter().all(|n| n.children.is_none()));

        let roots = build(&config, &Access::all(), "vault/a/b").unwrap();
        let top = roots[0].children.as_ref().unwrap();
        let names: Vec<_> = top.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["a", "global"]);
        let a = top[0].children.as_ref().unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!((a[0].name.as_str(), a[0].count), ("b", 3));
        assert_eq!(a[1].name, "top.md");
        let b = a[0].children.as_ref().unwrap();
        let names: Vec<_> = b.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["c", "one.md", "two.md"]);
        assert_eq!(b[0].count, 1);
        assert!(b[1].id.as_deref().unwrap().starts_with("index:"));
    }

    #[test]
    fn a_viewer_without_personal_access_sees_no_personal_source() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let acl = Acl::parse(
            r#"
            [client.reader]
            grants = [{ scope = "global", perm = "read" }]
            "#,
        )
        .unwrap();
        let roots = build(&config, &acl.access_for("reader"), "notes").unwrap();
        let names: Vec<_> = roots.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["vault"]);
        assert_eq!(
            children(&config, &acl.access_for("reader"), "notes").unwrap(),
            Vec::<Node>::new()
        );
        assert_eq!(
            daily::find(&config, &acl.access_for("reader"), "2026-10-30").unwrap(),
            None
        );
        let day = daily::find(&config, &Access::all(), "2026-10-30")
            .unwrap()
            .unwrap();
        assert!(day.id.starts_with("personal:"), "{day:?}");
        assert_eq!(
            daily::find(&config, &Access::all(), "2026-10-31").unwrap(),
            None
        );
    }

    #[test]
    fn five_thousand_notes_render_the_top_level() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let paths: Vec<String> = (0..5000)
            .map(|n| format!("vault/dir{}/note{n}.md", n % 50))
            .collect();
        add_docs(&config, &paths);
        let side = Side {
            tree: build(&config, &Access::all(), "").unwrap(),
            ..Side::default()
        };
        let html = ui::tree(&side).0;
        assert!(html.contains("vault"));
        assert_eq!(side.tree[0].count, 5001);
    }

    #[test]
    fn renumber_continues_after_the_fixed_marks() {
        assert_eq!(renumber("a ?1 b ?2 c ? d ?", 3), "a ?1 b ?2 c ?3 d ?4");
    }
}
