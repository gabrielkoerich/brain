use std::fmt::{self, Display, Formatter, Write as _};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, mpsc};
use std::{error, fs};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::config::{Config, Scope, Source};
use crate::store::acl::{Access, AclDeny};
use crate::store::db::{Apply, ApplyCx, ApplyOut, Writer, Written};
use crate::store::errors::{BadQuery, DocMissing, check_slug};
use crate::store::index::db_for;
use crate::store::sqlite::{Db, open_reader};
use crate::store::tasks::{self, Tasks, checkbox, hash_of, line_hash, valid_date};
use crate::vault::write::{self, Claimed, Key, NewRow, NoteText, Planned, Replayed, WriteDeny};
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
    let content = change_file(config, writer, access, (path, None), key, move |content| {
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

/// Appends `- [ ] text` to a note, or to today's daily note when `target` is `daily`. A project's
/// missing `todo.md` is created with the task, any other missing note is refused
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
    let todo = todo_project(config, &path);
    let content = change_file(config, writer, access, (&path, todo), key, move |content| {
        let mut out = content.to_string();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&item);
        Ok(Some(out))
    })
    .map_err(|err| name_todo(config, &path, err))?;
    let last = content.split_inclusive('\n').count().saturating_sub(1);
    changed_at(&path, &content, last)
}

/// The project of a `<vault>/projects/<project>/todo.md` path, not checked to be a valid name
fn todo_project<'a>(config: &Config, path: &'a str) -> Option<&'a str> {
    let vault = write::vault_source(config).ok()?;
    let project = path
        .strip_prefix(vault.name.as_str())?
        .strip_prefix("/projects/")?
        .strip_suffix("/todo.md")?;
    (!project.contains('/')).then_some(project)
}

/// Adds the todo path to use to the refusal of a missing note. It comes from the path the caller
/// sent, so it says nothing about what exists
fn name_todo(config: &Config, path: &str, err: anyhow::Error) -> anyhow::Error {
    let (Some(DocMissing(_)), Ok(vault)) = (err.downcast_ref(), write::vault_source(config)) else {
        return err;
    };
    let project = path
        .split_once("/projects/")
        .and_then(|(_, rest)| rest.split_once('/'))
        .map(|(project, _)| project)
        .filter(|project| check_slug(project, "project").is_ok())
        .unwrap_or("<project>");
    DocMissing(format!(
        "{path}, a missing note is created only at {}/projects/{project}/todo.md",
        vault.name
    ))
    .into()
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
    (path, todo): (&str, Option<&str>),
    key: Option<&Key>,
    change: impl FnOnce(&str) -> Result<Option<String>> + Send + 'static,
) -> Result<String> {
    if write::ensure_writable(config, path).is_err() {
        return edit::change(config, writer, access, path, key, change);
    }

    let (tx, rx) = mpsc::channel();
    writer.apply(Box::new(VaultJob {
        path: path.to_string(),
        todo: todo.map(str::to_string),
        access: access.clone(),
        key: key.cloned(),
        work: Mutex::new(Some((Box::new(change), tx))),
    }))?;
    rx.recv().context("writer stopped")
}

struct VaultJob {
    path: String,
    /// The project whose todo this path is, when a missing note may be created
    todo: Option<String>,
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
        let target = (self.path.as_str(), self.todo.as_deref());
        // A file with no row stays out, since `create_todo` refuses it until the watcher indexed it
        let mut known = vec![self.path.clone()];
        known.retain(|path| write::may_write(cx, &self.access, path));
        let out = write::caught_up(cx, &known, || {
            let (written, content, embeds) =
                vault_change(cx, target, &self.access, self.key.as_ref(), change)?;
            let _ = reply.send(content);
            Ok(ApplyOut {
                changed: !embeds.is_empty(),
                result: Ok(written),
                embeds,
            })
        });
        write::finish(out)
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
    (path, todo): (&str, Option<&str>),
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
            found = Some((db, row));
            break;
        }
    }
    let Some((db, (id, rev, scope, project, always))) = found else {
        let project = todo.ok_or_else(|| DocMissing(path.to_string()))?;
        return create_todo(cx, path, project, access, key, change);
    };
    if !access.allows_write(&scope, project.as_deref()) {
        return Err(AclDeny.into());
    }

    if always && !access.allows_admin(&scope, project.as_deref()) {
        return Err(WriteDeny("always-rule").into());
    }

    let file = write::file_of(config, path)?;
    let old = match fs::read_to_string(&file) {
        Ok(text) => text,
        // A plain error, which a client's spool retries once the watcher has dropped the row
        Err(err) if err.kind() == ErrorKind::NotFound && todo.is_some() => {
            bail!("{path} was removed and is still in the index, try again");
        }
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
    let Some(mut new) = change(&old)? else {
        return Ok((written(rev), old, Vec::new()));
    };
    // A task the owner adds or ticks is a hand edit, so the next handoff keeps it
    if !access.is_owner() {
        new = write::restamp(&old, new);
    }

    land(cx, db, file, &old, &new, key, |tx, hash| {
        tx.execute(
            "UPDATE docs SET hash = ?1, rev = ?2 WHERE id = ?3",
            params![hash, rev + 1, id],
        )?;
        Ok(id)
    })?;
    Ok((written(rev + 1), new, vec![(db, id)]))
}

/// Creates a project's todo note with the first task. The grant is checked first, so a token
/// without it gets the answer an existing note gives it
fn create_todo(
    cx: &ApplyCx<'_>,
    path: &str,
    project: &str,
    access: &Access,
    key: Option<&Key>,
    change: Change,
) -> Result<VaultOut> {
    let vault = write::vault_source(cx.config.context("writer has no vault")?)?;
    // A folder the config keeps private stays private, as for a note written there by hand
    let scope = match vault.scope_for(rel_of(path)) {
        private @ (Scope::Personal | Scope::Finance) => private,
        Scope::Global | Scope::Project => Scope::Project,
    };
    let db = db_for(scope);
    let scope = scope.as_str();
    if !access.allows_write(scope, Some(project)) {
        return Err(AclDeny.into());
    }

    check_slug(project, "project")?;
    if redact::redact(project).text != project {
        return Err(BadQuery("project is invalid".into()).into());
    }

    let file = real_file(vault, path)?;
    if file.try_exists()? {
        // Its frontmatter may name another scope, so it waits for the watcher to index it
        bail!("{path} is on disk and not in the index yet, try again");
    }

    let title = format!("{project} todo");
    let head = write::render_note(&NoteText {
        name: "todo",
        title: &title,
        doc_type: "doc",
        scope,
        project: Some(project),
        status: "active",
        always: false,
        supersedes: &[],
        source: None,
        agent: None,
        created: None,
        updated: None,
        body: &format!("# {title}"),
    });
    // Pinned, since decay does not count a task write as a use and would archive a list in use
    let mut head = write::rewrite(&head, &[("pinned", "true".into())], None);
    head.push('\n');
    let new = change(&head)?.context("a new todo needs a task")?;
    let mut written = Written {
        id: String::new(),
        path: path.to_string(),
        rev: 1,
        status: "active".into(),
        scope: scope.into(),
        project: Some(project.to_string()),
        superseded: Vec::new(),
    };
    // The claim starts from the head, so a replay after a crash looks for the task line alone
    let id = land(cx, db, file, &head, &new, key, |tx, hash| {
        let id = write::insert_doc(
            tx,
            &NewRow {
                path,
                hash,
                rev: 1,
                title: &title,
                doc_type: "doc",
                scope,
                project: Some(project),
                status: "active",
                created: None,
                updated: None,
                agent: None,
                source: None,
                name: Some("todo"),
                always: false,
            },
        )?;
        written.id = write::doc_id(db, id);
        write::log_event(tx, "task_add", &serde_json::to_string(&written)?)?;
        Ok(id)
    })?;
    Ok((written, new, vec![(db, id)]))
}

fn rel_of(path: &str) -> &str {
    path.split_once('/').map_or(path, |(_, rel)| rel)
}

/// The file of a new note. A path the disk holds under another name is refused, since the index
/// names a note by its real path and would drop a row at this one
fn real_file(vault: &Source, path: &str) -> Result<PathBuf> {
    let rel = Path::new(rel_of(path));
    let root = fs::canonicalize(&vault.path)
        .with_context(|| format!("resolve {}", vault.path.display()))?;
    let held = rel
        .ancestors()
        .map(|part| root.join(part))
        .find(|part| fs::symlink_metadata(part).is_ok());
    if let Some(held) = held
        && fs::canonicalize(&held).ok().as_ref() != Some(&held)
    {
        return Err(BadQuery(format!(
            "{path} is on disk under another name, by letter case or a symlink"
        ))
        .into());
    }

    Ok(vault.path.join(rel))
}

/// Writes `new` to the file and commits its row, which `row` stores under the hash it gets, with
/// the text, links and tasks the row holds
fn land(
    cx: &ApplyCx<'_>,
    db: Db,
    file: PathBuf,
    old: &str,
    new: &str,
    key: Option<&Key>,
    row: impl FnOnce(&Transaction<'_>, &str) -> Result<i64>,
) -> Result<i64> {
    let (conn, other) = match db {
        Db::Index => (cx.index, cx.personal),
        Db::Personal => (cx.personal, cx.index),
    };
    // The claim commits before the file changes, so a replay after a crash never writes twice
    if let Some(key) = key {
        let claimed = Claimed::new(&file, Some(old.as_bytes()), new.as_bytes());
        key.claim(cx.index, &claimed)?;
    }

    let commit = || -> Result<i64> {
        let tx = conn.unchecked_transaction()?;
        let id = row(&tx, &write::sha256_hex(new.as_bytes()))?;
        let redacted = redact::redact(new).text;
        write::replace_body(&tx, other, db, id, redacted.as_bytes())?;
        // The redacted text can have fewer lines, and a toggle needs the line numbers of the file
        let tags = crate::parse("note.md", &redacted).tags;
        tasks::store(&tx, id, &Tasks::scan(new, &tags))?;
        write::commit_files(
            tx,
            None,
            &[Planned {
                path: file,
                bytes: Some(new.as_bytes().to_vec()),
            }],
        )?;
        Ok(id)
    };
    commit().inspect_err(|_| {
        if let Some(key) = key {
            key.release(cx.index);
        }
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;
    use std::{result, thread};

    use rusqlite::types::Value;

    use super::*;
    use crate::vault::write::{CRASH_AFTER_RENAME, CRASH_BEFORE_RENAME, LOST};
    use crate::{
        config,
        config::ScopeRule,
        read::since,
        store::acl,
        upkeep::{decay, ingest},
        vault::write,
    };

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

        [client.blogger]
        grants = [
          { scope = "project", project = "blog", perm = "write" },
          { scope = "project", project = "123", perm = "write" },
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

    const BLOG: &str = "vault/projects/blog/todo.md";

    /// One keyed `task_add` as the MCP tool runs it
    fn add_keyed(
        config: &Config,
        writer: &Writer,
        client: &str,
        (path, text): (&str, &str),
        key: &str,
    ) -> Result<String> {
        write::once(config, writer, client, Some(key), "task_add", |key| {
            let changed = add(config, writer, &access(client), path, text, None, key)?;
            Ok(serde_json::to_string(&changed)?)
        })
    }

    #[test]
    fn a_first_task_creates_the_project_todo_and_the_next_one_lands_in_it() {
        let tree = Tree::new();
        let blogger = access("blogger");
        for project in ["blog", "123"] {
            let path = format!("vault/projects/{project}/todo.md");
            for text in ["draft the post", "fix the feed"] {
                add(
                    &tree.config,
                    &tree.writer,
                    &blogger,
                    &path,
                    text,
                    None,
                    None,
                )
                .unwrap();
            }
            assert_eq!(
                tree.file(&format!("projects/{project}/todo.md")),
                format!(
                    "---\nname: todo\ntitle: \"{project} todo\"\ntype: doc\nscope: project\nproject: {project}\nstatus: active\npinned: true\n---\n\n# {project} todo\n\n- [ ] draft the post\n- [ ] fix the feed\n"
                )
            );
        }

        let filter = Filter {
            project: Some("blog".into()),
            ..Filter::default()
        };
        let items = list(&tree.config, &blogger, &filter).unwrap();
        assert_eq!(texts(&items), vec!["draft the post", "fix the feed"]);
        assert!(items.iter().all(|item| item.writable && item.path == BLOG));
        let item = &items[1];
        let closed = done(
            &tree.config,
            &tree.writer,
            &blogger,
            BLOG,
            item.line,
            &item.hash,
            None,
        )
        .unwrap();
        assert!(closed.done);
        let since = since::since(
            &tree.config,
            "2000-01-01T00:00:00Z",
            Some("blog"),
            None,
            10,
            &blogger,
        )
        .unwrap();
        assert_eq!(since.changes.len(), 1, "{:?}", since.changes);
        assert_eq!(since.changes[0].path, BLOG);

        // An index built from the files alone holds the same rows
        let rows = |config: &Config| {
            let index = rusqlite::Connection::open(config.index_db()).unwrap();
            let mut stmt = index
                .prepare(
                    "SELECT path, hash, title, type, scope, project, status, name, always, created, updated
                     FROM docs WHERE path LIKE '%/todo.md' ORDER BY path",
                )
                .unwrap();
            stmt.query_map([], |row| {
                (0..11)
                    .map(|n| row.get::<_, Value>(n))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        let mut rebuilt = tree.config.clone();
        rebuilt.data_dir = tree.config.data_dir.join("rebuilt");
        fs::create_dir_all(&rebuilt.data_dir).unwrap();
        ingest::run(&rebuilt).unwrap();
        assert_eq!(rows(&tree.config).len(), 3);
        assert_eq!(rows(&tree.config), rows(&rebuilt));
    }

    #[test]
    fn a_retried_first_task_is_added_once() {
        let tree = Tree::new();
        let first = add_keyed(
            &tree.config,
            &tree.writer,
            "blogger",
            (BLOG, "draft"),
            "k-1",
        )
        .unwrap();
        let again = add_keyed(
            &tree.config,
            &tree.writer,
            "blogger",
            (BLOG, "draft"),
            "k-1",
        )
        .unwrap();
        assert_eq!(first, again);
        let text = tree.file("projects/blog/todo.md");
        assert_eq!(text.matches("- [ ] draft\n").count(), 1, "{text}");
    }

    #[test]
    fn a_first_task_that_crashed_around_its_rename_lands_once_on_replay() {
        for (point, lands_on_replay) in [(&CRASH_BEFORE_RENAME, true), (&CRASH_AFTER_RENAME, false)]
        {
            let tree = Tree::new();
            let file = tree.config.vault.join("projects/blog/todo.md");
            let task = (BLOG, "draft");
            point.lock().unwrap().push(file.clone());
            assert!(add_keyed(&tree.config, &tree.writer, "blogger", task, "k-1").is_err());
            assert_eq!(file.exists(), !lands_on_replay);
            let Tree {
                config,
                writer,
                _dir,
            } = tree;
            drop(writer);

            let writer = Writer::spawn_configured(&config, None, None, None).unwrap();
            ingest::ingest(&config, &writer).unwrap();
            if !lands_on_replay {
                // A later task and the owner change the file, and the replay still finds its own line
                add_keyed(&config, &writer, "blogger", (BLOG, "later"), "k-2").unwrap();
                let text = fs::read_to_string(&file).unwrap();
                write(&file, &text.replace("# blog todo", "# Blog tasks"));
            }
            expire_claims(&config);
            let answer = add_keyed(&config, &writer, "blogger", task, "k-1").unwrap();
            assert_eq!(answer != LOST, lands_on_replay, "{answer}");
            let text = fs::read_to_string(&file).unwrap();
            assert_eq!(text.matches("- [ ] draft\n").count(), 1, "{text}");
        }
    }

    #[test]
    fn two_first_tasks_at_once_land_in_one_note() {
        let tree = Tree::new();
        thread::scope(|scope| {
            for n in 0..8 {
                let tree = &tree;
                scope.spawn(move || {
                    add_keyed(
                        &tree.config,
                        &tree.writer,
                        "blogger",
                        (BLOG, &format!("task {n}")),
                        &format!("k-{n}"),
                    )
                    .unwrap();
                });
            }
        });
        let text = tree.file("projects/blog/todo.md");
        assert_eq!(text.matches("# blog todo\n").count(), 1, "{text}");
        for n in 0..8 {
            assert_eq!(text.matches(&format!("- [ ] task {n}\n")).count(), 1);
        }
        let filter = Filter {
            path: Some(BLOG.into()),
            ..Filter::default()
        };
        assert_eq!(
            list(&tree.config, &Access::all(), &filter).unwrap().len(),
            8
        );
    }

    #[test]
    fn a_token_without_the_grant_gets_one_answer_for_a_todo_that_is_there_and_one_that_is_not() {
        let tree = Tree::new();
        let before = tree.file("projects/shop/todo.md");
        for path in [
            "vault/projects/shop/todo.md",
            "vault/projects/other/todo.md",
            "vault/projects/an odd name/todo.md",
        ] {
            let err = add(
                &tree.config,
                &tree.writer,
                &access("blogger"),
                path,
                "sneak in",
                None,
                None,
            )
            .unwrap_err();
            assert!(err.downcast_ref::<AclDeny>().is_some(), "{path}: {err:#}");
        }
        assert_eq!(tree.file("projects/shop/todo.md"), before);
        assert!(!tree.config.vault.join("projects/other").exists());
        assert!(!tree.config.vault.join("projects/an odd name").exists());
    }

    #[test]
    fn any_other_missing_note_stays_refused_and_the_refusal_names_the_todo() {
        let tree = Tree::new();
        let owner = access("owner");
        let refuse = |path: &str| {
            let err = add(
                &tree.config,
                &tree.writer,
                &owner,
                path,
                "a typo",
                None,
                None,
            )
            .unwrap_err();
            let rel = path.split_once('/').unwrap().1;
            assert!(!tree.config.vault.join(rel).exists(), "{path}");
            err
        };
        for (path, todo) in [
            ("vault/projects/blog/tood.md", "vault/projects/blog/todo.md"),
            (
                "vault/projects/blog/sub/todo.md",
                "vault/projects/blog/todo.md",
            ),
            ("vault/todo.md", "vault/projects/<project>/todo.md"),
        ] {
            let err = refuse(path);
            assert!(err.downcast_ref::<DocMissing>().is_some(), "{err:#}");
            assert!(err.to_string().contains(todo), "{err:#}");
        }
        for path in [
            "vault/projects/.hidden/todo.md",
            "vault/projects/an odd name/todo.md",
            "vault/projects/a:b/todo.md",
        ] {
            let err = refuse(path);
            assert!(err.downcast_ref::<BadQuery>().is_some(), "{err:#}");
        }
        for path in ["vault/projects/../todo.md", "vault/projects//todo.md"] {
            let err = refuse(path);
            assert!(err.downcast_ref::<WriteDeny>().is_some(), "{err:#}");
        }
    }

    #[test]
    fn a_todo_the_index_does_not_match_yet_is_never_overwritten() {
        let tree = Tree::new();
        let file = tree.config.vault.join("projects/blog/todo.md");
        let by_hand = "---\nscope: personal\n---\n\n- [ ] by hand\n";
        write(&file, by_hand);
        let try_add = |path: &str| {
            add(
                &tree.config,
                &tree.writer,
                &access("owner"),
                path,
                "draft",
                None,
                None,
            )
        };
        // Neither error is a refusal, so a client's spool keeps the write and sends it again
        let err = try_add(BLOG).unwrap_err().to_string();
        assert!(err.contains("not in the index yet"), "{err}");
        assert_eq!(fs::read_to_string(&file).unwrap(), by_hand);

        let shop = tree.config.vault.join("projects/shop/todo.md");
        fs::remove_file(&shop).unwrap();
        let err = try_add("vault/projects/shop/todo.md")
            .unwrap_err()
            .to_string();
        assert!(err.contains("still in the index"), "{err}");

        ingest::ingest(&tree.config, &tree.writer).unwrap();
        try_add(BLOG).unwrap();
        try_add("vault/projects/shop/todo.md").unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            format!("{by_hand}- [ ] draft\n")
        );
        assert!(shop.exists());
    }

    #[test]
    fn a_todo_path_the_disk_holds_under_another_name_is_refused() {
        let tree = Tree::new();
        let projects = tree.config.vault.join("projects");
        let refuse = |path: &str| {
            let err = add(
                &tree.config,
                &tree.writer,
                &access("owner"),
                path,
                "draft",
                None,
                None,
            )
            .unwrap_err();
            assert!(err.downcast_ref::<BadQuery>().is_some(), "{path}: {err:#}");
        };
        fs::create_dir_all(projects.join("empty")).unwrap();
        symlink(projects.join("empty"), projects.join("linked")).unwrap();
        refuse("vault/projects/linked/todo.md");
        assert!(!projects.join("empty/todo.md").exists());

        fs::create_dir_all(projects.join("dangling")).unwrap();
        let link = projects.join("dangling/todo.md");
        symlink(projects.join("nowhere.md"), &link).unwrap();
        refuse("vault/projects/dangling/todo.md");
        assert!(link.is_symlink());

        // Only a disk that ignores letter case holds these two under another name
        if tree.config.vault.join("PROJECTS").exists() {
            refuse("vault/projects/Shop/todo.md");
            refuse("vault/projects/Empty/todo.md");
            assert!(!projects.join("empty/todo.md").exists());
        }
    }

    #[test]
    fn a_new_todo_keeps_the_private_scope_a_rule_gives_its_folder() {
        let tree = Tree::new();
        let mut config = tree.config.clone();
        config.sources[0].scope_rules = vec![ScopeRule {
            glob: "projects/blog/**".into(),
            scope: Scope::Personal,
        }];
        drop(tree.writer);
        let writer = Writer::spawn_configured(&config, None, None, None).unwrap();
        let try_add =
            |client: &str| add(&config, &writer, &access(client), BLOG, "draft", None, None);
        let err = try_add("blogger").unwrap_err();
        assert!(err.downcast_ref::<AclDeny>().is_some(), "{err:#}");
        assert!(!config.vault.join("projects/blog").exists());

        try_add("owner").unwrap();
        let filter = Filter {
            path: Some(BLOG.into()),
            ..Filter::default()
        };
        let items = list(&config, &access("owner"), &filter).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].scope, "personal");
        assert!(items[0].id.starts_with("personal:"), "{}", items[0].id);
        let blogger = list(&config, &access("blogger"), &filter).unwrap();
        assert!(blogger.is_empty(), "{blogger:?}");
        let stats = ingest::ingest(&config, &writer).unwrap();
        assert_eq!((stats.upserted, stats.deleted), (0, 0), "{stats:?}");
    }

    #[test]
    fn a_secret_as_the_project_name_is_refused_and_never_stored() {
        let tree = Tree::new();
        let path = format!("vault/projects/{}/todo.md", redact::github_token());
        let err = add(
            &tree.config,
            &tree.writer,
            &access("owner"),
            &path,
            "draft",
            None,
            None,
        )
        .unwrap_err();
        assert!(err.downcast_ref::<BadQuery>().is_some(), "{err:#}");
        assert!(!err.to_string().contains("ghp_"), "{err:#}");
        let rel = path.split_once('/').unwrap().1;
        assert!(!tree.config.vault.join(rel).exists());
    }

    #[test]
    fn decay_leaves_a_todo_in_use_alone_after_it_was_opened() {
        let tree = Tree::new();
        let owner = access("owner");
        let try_add = |text: &str| {
            add(&tree.config, &tree.writer, &owner, BLOG, text, None, None).unwrap();
        };
        try_add("draft");
        tree.writer.log_use(BLOG, "get").unwrap();
        try_add("a task from today");
        let report = decay::run(
            &tree.writer,
            &tree.config,
            &decay::Options {
                dry_run: true,
                today: clock::today() + 800,
                repos: None,
                scan: None,
            },
        )
        .unwrap();
        assert!(
            report.moves.iter().all(|next| next.path != BLOG),
            "{report:?}"
        );
    }

    #[test]
    fn a_task_whose_commit_failed_frees_its_key_and_lands_on_retry() {
        let tree = Tree::new();
        let index = Connection::open(tree.config.index_db()).unwrap();
        for (client, path, event) in [
            ("blogger", BLOG, "INSERT"),
            ("agent", "vault/projects/shop/todo.md", "UPDATE"),
        ] {
            let try_add = || add_keyed(&tree.config, &tree.writer, client, (path, "draft"), "k-1");
            index
                .execute_batch(&format!(
                    "CREATE TRIGGER stop BEFORE {event} ON docs BEGIN SELECT RAISE(ABORT, 'stop'); END"
                ))
                .unwrap();
            try_add().unwrap_err();
            index.execute_batch("DROP TRIGGER stop").unwrap();
            try_add().unwrap();
            let text = tree.file(path.split_once('/').unwrap().1);
            assert_eq!(text.matches("- [ ] draft\n").count(), 1, "{text}");
        }
    }
}
