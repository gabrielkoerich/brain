use std::fmt::{self, Display, Formatter, Write as _};
use std::io::ErrorKind;
use std::sync::{Mutex, mpsc};
use std::{error, fs};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::store::acl::{Access, AclDeny};
use crate::store::db::{Apply, ApplyCx, ApplyOut, Writer, Written};
use crate::store::errors::{BadQuery, DocMissing};
use crate::store::sqlite::{Db, open_reader};
use crate::store::tasks::{self, Tasks, checkbox, hash_of, line_hash, valid_date};
use crate::vault::write::{self, Claimed, Key, Planned, Replayed, WriteDeny};
use crate::{
    clock,
    text::redact,
    vault::{daily, edit},
};

/// The most tasks one list returns
pub const LIST_MAX: usize = 2000;

/// A task line as the list shows it
#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub id: String,
    pub path: String,
    pub title: String,
    pub scope: String,
    pub project: Option<String>,
    pub line: i64,
    pub hash: String,
    pub heading: Option<String>,
    pub text: String,
    pub done: bool,
    pub due: Option<String>,
    pub tags: Vec<String>,
    /// The caller may toggle this task
    pub writable: bool,
}

/// The task list filters. An empty value means any
#[derive(Debug, Default, Clone, Deserialize)]
pub struct Filter {
    pub project: Option<String>,
    pub tag: Option<String>,
    /// A path prefix, such as `vault/projects/shop`
    pub path: Option<String>,
    /// Also list done tasks
    #[serde(default)]
    pub done: bool,
}

impl Filter {
    #[must_use]
    pub fn normalized(self) -> Self {
        let keep = |value: Option<String>| {
            value
                .map(|value| value.trim().trim_start_matches('#').to_string())
                .filter(|value| !value.is_empty())
        };
        Self {
            project: keep(self.project),
            tag: keep(self.tag),
            path: keep(self.path),
            done: self.done,
        }
    }
}

/// Open tasks by due date, and the done ones when the filter asks for them
#[derive(Debug, Default, Clone, Serialize)]
pub struct Groups {
    pub overdue: Vec<Item>,
    pub today: Vec<Item>,
    pub upcoming: Vec<Item>,
    pub no_date: Vec<Item>,
    pub done: Vec<Item>,
}

/// The line is not the task the caller saw, so nothing was written
#[derive(Debug)]
pub struct TaskStale;

impl Display for TaskStale {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("the task line changed since it was listed")
    }
}

impl error::Error for TaskStale {}

/// A task line after a write
#[derive(Debug, Clone, Serialize)]
pub struct Changed {
    pub path: String,
    pub line: i64,
    pub hash: String,
    pub done: bool,
    pub text: String,
}

/// The tasks the caller may read, filtered in SQL, open ones first by due date
pub fn list(config: &Config, access: &Access, filter: &Filter) -> Result<Vec<Item>> {
    if !access.has_read() {
        return Err(AclDeny.into());
    }

    access.check_filters(None, filter.project.as_deref())?;
    let mut out = Vec::new();
    for (db, file, open) in [
        (Db::Index, config.index_db(), access.opens_index()),
        (Db::Personal, config.personal_db(), access.opens_personal()),
    ] {
        if !open {
            continue;
        }

        let conn = open_reader(&file)?;
        out.extend(query(&conn, db, access, filter)?);
    }
    for item in &mut out {
        item.writable = writable(config, access, item);
    }
    out.sort_by(|a, b| {
        a.done
            .cmp(&b.done)
            .then(a.due.is_none().cmp(&b.due.is_none()))
            .then(a.due.cmp(&b.due))
            .then(a.path.cmp(&b.path))
            .then(a.line.cmp(&b.line))
    });
    out.truncate(LIST_MAX);
    Ok(out)
}

fn query(conn: &Connection, db: Db, access: &Access, filter: &Filter) -> Result<Vec<Item>> {
    let (acl, mut args) = access.sql();
    let mut sql = format!(
        "SELECT d.id, d.path, d.title, d.scope, d.project, t.line, t.hash, t.heading, t.text, t.done, t.due, t.tags
         FROM tasks t JOIN docs d ON d.id = t.doc_id
         WHERE d.status IN ('active', 'stale'){acl}"
    );
    if !filter.done {
        sql.push_str(" AND t.done = 0");
    }
    if let Some(project) = &filter.project {
        sql.push_str(" AND d.project = ?");
        args.push(project.clone());
    }
    if let Some(tag) = &filter.tag {
        sql.push_str(
            " AND (instr(lower(t.tags), lower(?)) > 0 OR instr(lower(t.note_tags), lower(?)) > 0)",
        );
        let padded = format!(" {tag} ");
        args.push(padded.clone());
        args.push(padded);
    }
    if let Some(path) = &filter.path {
        sql.push_str(" AND instr(d.path, ?) = 1");
        args.push(path.clone());
    }
    let _ = write!(sql, " LIMIT {LIST_MAX}");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), |row| {
        let tags: String = row.get(11)?;
        Ok(Item {
            id: write::doc_id(db, row.get(0)?),
            path: row.get(1)?,
            title: row.get(2)?,
            scope: row.get(3)?,
            project: row.get(4)?,
            line: row.get(5)?,
            hash: row.get(6)?,
            heading: row.get(7)?,
            text: row.get(8)?,
            done: row.get(9)?,
            due: row.get(10)?,
            tags: tags.split_whitespace().map(str::to_string).collect(),
            writable: false,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Vault notes follow the grants, a note in another source only the owner's editor
fn writable(config: &Config, access: &Access, item: &Item) -> bool {
    if write::ensure_writable(config, &item.path).is_ok() {
        return access.allows_write(&item.scope, item.project.as_deref());
    }

    edit::writable(config, access, &item.path)
}

/// Splits a sorted list into the groups of the tasks page, with `today` as `YYYY-MM-DD`
pub fn group(items: Vec<Item>, today: &str) -> Groups {
    let mut groups = Groups::default();
    for item in items {
        let bucket = match (item.done, item.due.as_deref()) {
            (true, _) => &mut groups.done,
            (false, None) => &mut groups.no_date,
            (false, Some(due)) if due < today => &mut groups.overdue,
            (false, Some(due)) if due == today => &mut groups.today,
            (false, Some(_)) => &mut groups.upcoming,
        };
        bucket.push(item);
    }
    groups
}

/// Flips `[ ]` and `[x]` on the line when it still has `hash`
pub fn toggle(
    config: &Config,
    writer: &Writer,
    access: &Access,
    path: &str,
    line: i64,
    hash: &str,
) -> Result<Changed> {
    set(config, writer, access, path, (line, hash), None, None)
}

/// Closes the task on the line. A retry after it closed finds it done and changes nothing
pub fn done(
    config: &Config,
    writer: &Writer,
    access: &Access,
    path: &str,
    line: i64,
    hash: &str,
    key: Option<&Key>,
) -> Result<Changed> {
    set(config, writer, access, path, (line, hash), Some(true), key)
}

fn set(
    config: &Config,
    writer: &Writer,
    access: &Access,
    path: &str,
    (line, hash): (i64, &str),
    want: Option<bool>,
    key: Option<&Key>,
) -> Result<Changed> {
    let index = usize::try_from(line)
        .ok()
        .and_then(|line| line.checked_sub(1))
        .ok_or_else(|| BadQuery("line numbers start at 1".into()))?;
    let hash = hash.to_string();
    let content = change_file(config, writer, access, path, key, move |content| {
        let mut lines: Vec<String> = content.split_inclusive('\n').map(str::to_string).collect();
        let raw = lines.get(index).ok_or(TaskStale)?;
        let body = raw.trim_end_matches(['\n', '\r']);
        let end = raw[body.len()..].to_string();
        let mark = checkbox(body).ok_or(TaskStale)?;
        if line_hash(body) != hash {
            if want == Some(true) && mark.done && line_hash(&with_mark(body, mark.at, OPEN)) == hash
            {
                return Ok(None);
            }

            return Err(TaskStale.into());
        }

        let next = want.unwrap_or(!mark.done);
        if next == mark.done {
            return Ok(None);
        }

        lines[index] = format!(
            "{}{end}",
            with_mark(body, mark.at, if next { DONE } else { OPEN })
        );
        Ok(Some(lines.concat()))
    })?;
    changed_at(path, &content, index)
}

const DONE: &str = "x";
const OPEN: &str = " ";

fn with_mark(line: &str, at: usize, mark: &str) -> String {
    let mut out = line.to_string();
    out.replace_range(at..=at, mark);
    out
}

/// Appends `- [ ] text` to a note, or to today's daily note when `target` is `daily`
pub fn add(
    config: &Config,
    writer: &Writer,
    access: &Access,
    target: &str,
    text: &str,
    due: Option<&str>,
    key: Option<&Key>,
) -> Result<Changed> {
    let text = redact::redact(text.trim()).text;
    if text.is_empty() || text.contains(['\n', '\r']) {
        return Err(BadQuery("a task is one line of text".into()).into());
    }

    let due = due.map(str::trim).filter(|due| !due.is_empty());
    if due.is_some_and(|due| !valid_date(due)) {
        return Err(BadQuery("due is a date such as 2026-11-05".into()).into());
    }

    let path = if target == "daily" {
        daily::ensure(config, writer, access, &clock::today_date())?
    } else {
        target.to_string()
    };
    let item = match due {
        Some(due) => format!("- [ ] {text} due:{due}\n"),
        None => format!("- [ ] {text}\n"),
    };
    let content = change_file(config, writer, access, &path, key, move |content| {
        let mut out = content.to_string();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&item);
        Ok(Some(out))
    })?;
    let last = content.split_inclusive('\n').count().saturating_sub(1);
    changed_at(&path, &content, last)
}

fn changed_at(path: &str, content: &str, index: usize) -> Result<Changed> {
    let raw = content
        .split_inclusive('\n')
        .nth(index)
        .map(|line| line.trim_end_matches(['\n', '\r']))
        .ok_or(TaskStale)?;
    let redacted = redact::redact(raw).text;
    let mark = checkbox(&redacted).ok_or(TaskStale)?;
    Ok(Changed {
        path: path.to_string(),
        line: i64::try_from(index + 1).unwrap_or(i64::MAX),
        hash: hash_of(&redacted),
        done: mark.done,
        text: mark.text.to_string(),
    })
}

type Change = Box<dyn FnOnce(&str) -> Result<Option<String>> + Send>;

/// Runs `change` on the note's text on the writer, and returns the text the file holds after.
/// A vault note goes through the grants, a note in another source only through the owner's editor
fn change_file(
    config: &Config,
    writer: &Writer,
    access: &Access,
    path: &str,
    key: Option<&Key>,
    change: impl FnOnce(&str) -> Result<Option<String>> + Send + 'static,
) -> Result<String> {
    if write::ensure_writable(config, path).is_err() {
        return edit::change(config, writer, access, path, key, change);
    }

    let (tx, rx) = mpsc::channel();
    writer.apply(Box::new(VaultJob {
        path: path.to_string(),
        access: access.clone(),
        key: key.cloned(),
        work: Mutex::new(Some((Box::new(change), tx))),
    }))?;
    rx.recv().context("writer stopped")
}

struct VaultJob {
    path: String,
    access: Access,
    key: Option<Key>,
    work: Mutex<Option<(Change, mpsc::Sender<String>)>>,
}

impl Apply for VaultJob {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        let work = self
            .work
            .into_inner()
            .unwrap_or_else(|err| err.into_inner());
        let Some((change, reply)) = work else {
            return failed(anyhow::anyhow!("task job ran twice"));
        };
        match vault_change(cx, &self.path, &self.access, self.key.as_ref(), change) {
            Ok((written, content, embeds)) => {
                let _ = reply.send(content);
                ApplyOut {
                    changed: !embeds.is_empty(),
                    result: Ok(written),
                    embeds,
                }
            }
            Err(err) => failed(err),
        }
    }
}

fn failed(err: anyhow::Error) -> ApplyOut {
    ApplyOut {
        result: Err(err),
        embeds: Vec::new(),
        changed: false,
    }
}

type VaultOut = (Written, String, Vec<(Db, i64)>);

fn vault_change(
    cx: &ApplyCx<'_>,
    path: &str,
    access: &Access,
    key: Option<&Key>,
    change: Change,
) -> Result<VaultOut> {
    let config = cx.config.context("writer has no vault")?;
    if let Some(key) = key
        && key.taken(cx.index)?
    {
        return Err(Replayed.into());
    }

    let mut found = None;
    for (db, conn) in [(Db::Index, cx.index), (Db::Personal, cx.personal)] {
        let row: Option<(i64, i64, String, Option<String>, bool)> = conn
            .query_row(
                "SELECT id, rev, scope, project, always FROM docs WHERE path = ?1",
                [path],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        if let Some(row) = row {
            found = Some((db, conn, row));
            break;
        }
    }
    let (db, conn, (id, rev, scope, project, always)) =
        found.ok_or_else(|| DocMissing(path.to_string()))?;
    if !access.allows_write(&scope, project.as_deref()) {
        return Err(AclDeny.into());
    }

    if always && !access.allows_admin(&scope, project.as_deref()) {
        return Err(WriteDeny("always-rule").into());
    }

    let file = write::file_of(config, path)?;
    let old = match fs::read_to_string(&file) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(DocMissing(path.to_string()).into());
        }
        Err(err) => return Err(err).with_context(|| format!("read {}", file.display())),
    };
    let written = |rev| Written {
        id: write::doc_id(db, id),
        path: path.to_string(),
        rev,
        status: String::new(),
        scope: scope.clone(),
        project: project.clone(),
        superseded: Vec::new(),
    };
    let Some(new) = change(&old)? else {
        return Ok((written(rev), old, Vec::new()));
    };

    let other = match db {
        Db::Index => cx.personal,
        Db::Personal => cx.index,
    };
    // The claim commits before the file changes, so a replay after a crash never writes twice
    if let Some(key) = key {
        let claimed = Claimed::new(&file, Some(old.as_bytes()), new.as_bytes());
        key.claim(cx.index, &claimed)?;
    }

    let commit = || -> Result<()> {
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE docs SET hash = ?1, rev = ?2 WHERE id = ?3",
            params![write::sha256_hex(new.as_bytes()), rev + 1, id],
        )?;
        let redacted = redact::redact(&new).text;
        write::replace_body(&tx, other, db, id, redacted.as_bytes())?;
        // The redacted text can have fewer lines, and a toggle needs the line numbers of the file
        let tags = crate::parse("note.md", &redacted).tags;
        tasks::store(&tx, id, &Tasks::scan(&new, &tags))?;
        write::commit_files(
            tx,
            None,
            &[Planned {
                path: file,
                bytes: Some(new.clone().into_bytes()),
            }],
        )
    };
    if let Err(err) = commit() {
        if let Some(key) = key {
            key.release(cx.index);
        }
        return Err(err);
    }

    Ok((written(rev + 1), new, vec![(db, id)]))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::result;

    use super::*;
    use crate::vault::write::{CRASH_AFTER_RENAME, CRASH_BEFORE_RENAME, LOST};
    use crate::{config, store::acl, upkeep::ingest, vault::write};

    struct Tree {
        config: Config,
        writer: Writer,
        _dir: tempfile::TempDir,
    }

    const ACL: &str = r#"
        [client.agent]
        grants = [
          { scope = "global", perm = "read" },
          { scope = "project", project = "shop", perm = "write" },
        ]

        [client.owner]
        grants = [{ scope = "*", perm = "admin" }]
    "#;

    impl Tree {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let vault = dir.path().join("vault");
            let notes = dir.path().join("notes");
            let data = dir.path().join("data");
            for path in [&vault, &notes, &data] {
                fs::create_dir_all(path).unwrap();
            }
            write(
                &vault.join("projects/shop/todo.md"),
                "---\ntitle: Shop todo\nscope: project\nproject: shop\n---\n\n# Todo\n\n- [ ] fix the cache due:2026-10-01\n- [ ] ship it due:2026-10-31\n- [x] done already\n",
            );
            write(
                &vault.join("projects/shop/later.md"),
                "---\ntitle: Shop later\nscope: project\nproject: shop\n---\n\n- [ ] plan the next release due:2026-12-24 #release\n- [ ] someday\n",
            );
            write(
                &vault.join("personal/home.md"),
                "---\ntitle: Home\nscope: personal\n---\n\n- [ ] call the plumber due:2026-11-02\n",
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
                [[sources]]
                name = "notes"
                path = "{notes}"
                glob = "**/*.md"
                scope = "global"
                read_only = true
                ui_writable = true
                "#,
                vault = vault.display(),
                notes = notes.display(),
                data = data.display(),
            ))
            .unwrap();
            let writer = Writer::spawn_configured(&config, None, None, None).unwrap();
            ingest::ingest(&config, &writer).unwrap();
            Self {
                config,
                writer,
                _dir: dir,
            }
        }

        fn file(&self, rel: &str) -> String {
            fs::read_to_string(self.config.vault.join(rel)).unwrap()
        }

        fn item(&self, access: &Access, text: &str) -> Item {
            let filter = Filter {
                done: true,
                ..Filter::default()
            };
            list(&self.config, access, &filter)
                .unwrap()
                .into_iter()
                .find(|item| item.text.starts_with(text))
                .unwrap_or_else(|| panic!("no task {text}"))
        }
    }

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn access(client: &str) -> Access {
        acl::parse(ACL).unwrap().access_for(client)
    }

    fn texts(items: &[Item]) -> Vec<&str> {
        items.iter().map(|item| item.text.as_str()).collect()
    }

    #[test]
    fn tasks_from_three_notes_land_in_their_due_groups() {
        let tree = Tree::new();
        let items = list(&tree.config, &Access::all(), &Filter::default()).unwrap();
        let groups = group(items, "2026-10-31");
        assert_eq!(texts(&groups.overdue), vec!["fix the cache due:2026-10-01"]);
        assert_eq!(texts(&groups.today), vec!["ship it due:2026-10-31"]);
        assert_eq!(
            texts(&groups.upcoming),
            vec![
                "call the plumber due:2026-11-02",
                "plan the next release due:2026-12-24 #release"
            ]
        );
        assert_eq!(texts(&groups.no_date), vec!["someday"]);
        assert!(groups.done.is_empty());

        let filter = Filter {
            done: true,
            ..Filter::default()
        };
        let groups = group(
            list(&tree.config, &Access::all(), &filter).unwrap(),
            "2026-10-31",
        );
        assert_eq!(texts(&groups.done), vec!["done already"]);

        let filter = Filter {
            tag: Some("release".into()),
            ..Filter::default()
        };
        let items = list(&tree.config, &Access::all(), &filter).unwrap();
        assert_eq!(
            texts(&items),
            vec!["plan the next release due:2026-12-24 #release"]
        );

        let filter = Filter {
            path: Some("vault/projects/shop/todo".into()),
            ..Filter::default()
        };
        assert_eq!(
            list(&tree.config, &Access::all(), &filter).unwrap().len(),
            2
        );

        // The agent reads its project, never the personal note
        let items = list(&tree.config, &access("agent"), &Filter::default()).unwrap();
        assert_eq!(items.len(), 4);
        assert!(
            items
                .iter()
                .all(|item| item.project.as_deref() == Some("shop"))
        );
        assert!(items.iter().all(|item| item.writable));
    }

    #[test]
    fn a_toggle_rewrites_only_its_line_and_a_changed_line_conflicts() {
        let tree = Tree::new();
        let before = tree.file("projects/shop/todo.md");
        let item = tree.item(&Access::all(), "ship it");
        let changed = toggle(
            &tree.config,
            &tree.writer,
            &Access::all(),
            &item.path,
            item.line,
            &item.hash,
        )
        .unwrap();
        assert!(changed.done);
        let after = tree.file("projects/shop/todo.md");
        assert_eq!(
            after,
            before.replace(
                "- [ ] ship it due:2026-10-31",
                "- [x] ship it due:2026-10-31"
            )
        );
        let item = tree.item(&Access::all(), "ship it");
        assert!(item.done);
        assert_eq!(item.hash, changed.hash);

        // The old hash no longer matches, so a second click changes nothing
        let err = toggle(
            &tree.config,
            &tree.writer,
            &Access::all(),
            &item.path,
            item.line,
            &line_hash("- [ ] ship it due:2026-10-31"),
        )
        .unwrap_err();
        assert!(err.downcast_ref::<TaskStale>().is_some(), "{err:#}");
        assert_eq!(tree.file("projects/shop/todo.md"), after);

        // An edit from outside moves the line, and the listed hash fails there too
        let item = tree.item(&Access::all(), "fix the cache");
        let moved = after.replace("# Todo\n", "# Todo\n\nA new paragraph.\n");
        write(&tree.config.vault.join("projects/shop/todo.md"), &moved);
        let err = toggle(
            &tree.config,
            &tree.writer,
            &Access::all(),
            &item.path,
            item.line,
            &item.hash,
        )
        .unwrap_err();
        assert!(err.downcast_ref::<TaskStale>().is_some(), "{err:#}");
        assert_eq!(tree.file("projects/shop/todo.md"), moved);
    }

    #[test]
    fn an_agent_adds_and_closes_project_tasks_and_cannot_touch_personal_ones() {
        let tree = Tree::new();
        let agent = access("agent");
        let added = add(
            &tree.config,
            &tree.writer,
            &agent,
            "vault/projects/shop/later.md",
            "write the docs",
            Some("2026-11-05"),
            None,
        )
        .unwrap();
        assert!(!added.done);
        assert!(
            tree.file("projects/shop/later.md")
                .ends_with("- [ ] someday\n- [ ] write the docs due:2026-11-05\n")
        );
        let item = tree.item(&agent, "write the docs");
        assert_eq!(item.due.as_deref(), Some("2026-11-05"));
        assert_eq!(
            (item.line, item.hash.as_str()),
            (added.line, added.hash.as_str())
        );

        let closed = done(
            &tree.config,
            &tree.writer,
            &agent,
            &item.path,
            item.line,
            &item.hash,
            None,
        )
        .unwrap();
        assert!(closed.done);
        // A retry with the hash it listed finds the task closed and succeeds
        let again = done(
            &tree.config,
            &tree.writer,
            &agent,
            &item.path,
            item.line,
            &item.hash,
            None,
        )
        .unwrap();
        assert!(again.done);
        assert!(tree.item(&agent, "write the docs").done);

        let home = tree.item(&Access::all(), "call the plumber");
        let before = tree.file("personal/home.md");
        let err = done(
            &tree.config,
            &tree.writer,
            &agent,
            &home.path,
            home.line,
            &home.hash,
            None,
        )
        .unwrap_err();
        assert!(err.downcast_ref::<AclDeny>().is_some(), "{err:#}");
        let err = add(
            &tree.config,
            &tree.writer,
            &agent,
            &home.path,
            "sneak in",
            None,
            None,
        )
        .unwrap_err();
        assert!(err.downcast_ref::<AclDeny>().is_some(), "{err:#}");
        assert_eq!(tree.file("personal/home.md"), before);

        // The journal sits in a source only the owner writes
        let err = add(
            &tree.config,
            &tree.writer,
            &agent,
            "daily",
            "agent note",
            None,
            None,
        )
        .unwrap_err();
        assert!(err.downcast_ref::<WriteDeny>().is_some(), "{err:#}");
    }

    #[test]
    fn the_owner_adds_to_the_daily_note_and_toggles_it() {
        let tree = Tree::new();
        let owner = access("owner");
        let added = add(
            &tree.config,
            &tree.writer,
            &owner,
            "daily",
            "buy milk",
            None,
            None,
        )
        .unwrap();
        assert!(added.path.starts_with("notes/journal/"), "{}", added.path);
        let item = tree.item(&owner, "buy milk");
        assert_eq!(item.line, added.line);
        let changed = toggle(
            &tree.config,
            &tree.writer,
            &owner,
            &item.path,
            item.line,
            &item.hash,
        )
        .unwrap();
        assert!(changed.done);
        assert!(tree.item(&owner, "buy milk").done);
    }

    #[test]
    fn a_keyed_task_add_on_a_personal_note_that_crashed_after_its_rename_never_adds_twice() {
        let tree = Tree::new();
        let owner = access("owner");
        let path = tree.item(&owner, "call the plumber").path;
        let path = path.as_str();
        let Tree {
            config,
            writer,
            _dir,
        } = tree;
        let add_once = |writer: &Writer| {
            write::once(
                &config,
                writer,
                "owner",
                Some("crash-p"),
                "task_add",
                |key| {
                    let changed = add(&config, writer, &owner, path, "fix the sink", None, key)?;
                    Ok(serde_json::to_string(&changed)?)
                },
            )
        };

        // The file is renamed and the writer dies before the personal.db commit
        let file = config.vault.join("personal/home.md");
        CRASH_AFTER_RENAME.lock().unwrap().push(file.clone());
        assert!(add_once(&writer).is_err());
        drop(writer);
        let text = fs::read_to_string(&file).unwrap();
        assert_eq!(text.matches("fix the sink").count(), 1, "{text}");
        let personal = rusqlite::Connection::open(config.personal_db()).unwrap();
        let rows: i64 = personal
            .query_row("SELECT count(*) FROM docs WHERE path = ?1", [path], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 1);

        let writer = Writer::spawn_configured(&config, None, None, None).unwrap();
        let index = rusqlite::Connection::open(config.index_db()).unwrap();
        index
            .execute(
                "UPDATE idempotency SET created = datetime('now', '-11 minutes')",
                [],
            )
            .unwrap();
        assert_eq!(add_once(&writer).unwrap(), LOST);
        let text = fs::read_to_string(&file).unwrap();
        assert_eq!(text.matches("fix the sink").count(), 1, "{text}");
    }

    /// Runs a keyed write that dies after its claim and before the rename of `file`
    fn crash_before_rename(file: &Path, write: impl FnOnce() -> Result<String>) {
        CRASH_BEFORE_RENAME.lock().unwrap().push(file.to_path_buf());
        assert!(write().is_err());
    }

    fn claims(config: &Config) -> Vec<String> {
        let index = rusqlite::Connection::open(config.index_db()).unwrap();
        let mut stmt = index.prepare("SELECT claim FROM idempotency").unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .collect::<result::Result<_, _>>()
            .unwrap()
    }

    fn expire_claims(config: &Config) {
        let index = rusqlite::Connection::open(config.index_db()).unwrap();
        index
            .execute(
                "UPDATE idempotency SET created = datetime('now', '-11 minutes')",
                [],
            )
            .unwrap();
    }

    #[test]
    fn a_claim_stores_hashes_and_no_text_of_a_secret_or_personal_task() {
        let secret = format!("ghp_{}", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8");
        let tree = Tree::new();
        let todo = tree.config.vault.join("projects/shop/todo.md");
        let text = format!(
            "{}- [ ] rotate the token {secret}\n",
            tree.file("projects/shop/todo.md")
        );
        write(&todo, &text);
        ingest::ingest(&tree.config, &tree.writer).unwrap();
        let owner = access("owner");
        let item = tree.item(&owner, "rotate the token");
        let path = tree.item(&owner, "call the plumber").path;
        let Tree {
            config,
            writer,
            _dir,
        } = tree;
        let close = |writer: &Writer| {
            write::once(
                &config,
                writer,
                "owner",
                Some("k-done"),
                "task_done",
                |key| {
                    let changed = done(
                        &config, writer, &owner, &item.path, item.line, &item.hash, key,
                    )?;
                    Ok(serde_json::to_string(&changed)?)
                },
            )
        };
        let home = config.vault.join("personal/home.md");
        let path = path.as_str();
        let add_once = |writer: &Writer| {
            write::once(&config, writer, "owner", Some("k-add"), "task_add", |key| {
                let changed = add(&config, writer, &owner, path, "pay the gardener", None, key)?;
                Ok(serde_json::to_string(&changed)?)
            })
        };
        crash_before_rename(&todo, || close(&writer));
        drop(writer);
        let writer = Writer::spawn_configured(&config, None, None, None).unwrap();
        crash_before_rename(&home, || add_once(&writer));
        drop(writer);

        let stored = claims(&config);
        assert_eq!(stored.len(), 2, "{stored:?}");
        for claim in &stored {
            for text in ["ghp_", "rotate", "pay the gardener", "plumber"] {
                assert!(!claim.contains(text), "{claim}");
            }
            let claim: serde_json::Value = serde_json::from_str(claim).unwrap();
            assert_eq!(claim["added"].as_str().map(str::len), Some(64), "{claim}");
        }

        // The replays land the writes, and the stored results keep no claim
        let writer = Writer::spawn_configured(&config, None, None, None).unwrap();
        expire_claims(&config);
        assert_ne!(close(&writer).unwrap(), LOST);
        assert_ne!(add_once(&writer).unwrap(), LOST);
        assert!(
            fs::read_to_string(&todo)
                .unwrap()
                .contains("- [x] rotate the token")
        );
        assert_eq!(claims(&config), vec![String::new(), String::new()]);
    }

    #[test]
    fn a_keyed_task_add_on_a_personal_note_that_crashed_before_its_rename_lands_on_replay() {
        let tree = Tree::new();
        let owner = access("owner");
        let path = tree.item(&owner, "call the plumber").path;
        let path = path.as_str();
        let Tree {
            config,
            writer,
            _dir,
        } = tree;
        let add_once = |writer: &Writer| {
            write::once(
                &config,
                writer,
                "owner",
                Some("crash-b"),
                "task_add",
                |key| {
                    let changed = add(&config, writer, &owner, path, "fix the sink", None, key)?;
                    Ok(serde_json::to_string(&changed)?)
                },
            )
        };
        let file = config.vault.join("personal/home.md");
        crash_before_rename(&file, || add_once(&writer));
        drop(writer);
        assert!(!fs::read_to_string(&file).unwrap().contains("fix the sink"));

        let writer = Writer::spawn_configured(&config, None, None, None).unwrap();
        expire_claims(&config);
        let answer = add_once(&writer).unwrap();
        assert_ne!(answer, LOST);
        assert_eq!(add_once(&writer).unwrap(), answer);
        let text = fs::read_to_string(&file).unwrap();
        assert_eq!(text.matches("fix the sink").count(), 1, "{text}");
    }

    #[test]
    fn a_write_claimed_before_the_upgrade_and_never_renamed_lands_on_replay_after_it() {
        let tree = Tree::new();
        let owner = access("owner");
        let path = tree.item(&owner, "call the plumber").path;
        let path = path.as_str();
        let Tree {
            config,
            writer,
            _dir,
        } = tree;
        let add_once = |writer: &Writer| {
            write::once(
                &config,
                writer,
                "owner",
                Some("crash-u"),
                "task_add",
                |key| {
                    let changed = add(&config, writer, &owner, path, "fix the sink", None, key)?;
                    Ok(serde_json::to_string(&changed)?)
                },
            )
        };
        let file = config.vault.join("personal/home.md");
        crash_before_rename(&file, || add_once(&writer));
        drop(writer);

        // The claim takes the shape a release before 013 stored, with the added text
        let index = rusqlite::Connection::open(config.index_db()).unwrap();
        index
            .execute_batch(
                "UPDATE idempotency SET claim = json_set(json_remove(claim, '$.lines', '$.seen'), '$.added', '- [ ] fix the sink\n');
                 DROP TABLE scrubs;
                 ALTER TABLE tokens DROP COLUMN expires;
                 ALTER TABLE tokens DROP COLUMN last_used;
                 DROP INDEX docs_source;
                 ALTER TABLE chunks DROP COLUMN byte_start;
                 DROP TABLE session_fts;
                 PRAGMA user_version = 12;",
            )
            .unwrap();
        drop(index);
        let writer = Writer::spawn_configured(&config, None, None, None).unwrap();
        assert!(claims(&config)[0].contains("\"after\""));
        expire_claims(&config);
        assert_ne!(add_once(&writer).unwrap(), LOST);
        let text = fs::read_to_string(&file).unwrap();
        assert_eq!(text.matches("fix the sink").count(), 1, "{text}");
        assert!(!claims(&config)[0].contains("fix the sink"));
    }
}
