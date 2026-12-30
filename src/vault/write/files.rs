use std::fmt::Write as _;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};

use super::keys::store_key;
use super::{Active, Planned, Row, Saved, WriteDeny, finish};
use crate::config::{Config, Scope, Source};
use crate::store::acl::{Access, AclDeny};
use crate::store::db::{ApplyCx, ApplyOut, INSERT_LINK, Written};
use crate::store::errors::BadQuery;
use crate::store::index::{db_chunks, index_now, index_paths};
use crate::store::sqlite::Db;
use crate::store::tasks::Tasks;
use crate::text::frontmatter::{carried, split_and_parse, split_raw};
use crate::text::fsio::atomic_write;
use crate::text::props::Props;
use crate::text::redact::Redacted;
use crate::text::scan::{Heading, heading_path_at, headings, parse_atx_heading};
use crate::{
    LinkKind, parse,
    store::{db, tasks},
    text::{meta, props, section},
};

pub(super) fn archive_row(
    tx: &Transaction<'_>,
    config: &Config,
    row: &Active,
    now: &str,
) -> Result<Planned> {
    let file = file_of(config, &row.path)?;
    let old = fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
    let content = rewrite(
        &old,
        &[("status", "superseded".into()), ("updated", now.into())],
        None,
    );
    let bytes = content.into_bytes();
    let hash = sha256_hex(&bytes);
    let new_path = archived_doc_path(&row.path, row.id);
    tx.execute(
        "UPDATE docs SET path = ?1, hash = ?2, rev = ?3, status = 'superseded', updated = ?4 WHERE id = ?5",
        params![new_path, hash, row.rev + 1, now, row.id],
    )?;
    Ok(Planned {
        path: file_of(config, &new_path)?,
        bytes: Some(bytes),
    })
}

pub(crate) fn commit_files(tx: Transaction<'_>, planned: &[Planned]) -> Result<()> {
    #[cfg(test)]
    crash_point(&CRASH_BEFORE_RENAME, planned);
    let saved = write_files(planned)?;
    #[cfg(test)]
    crash_point(&CRASH_AFTER_RENAME, planned);
    if let Err(err) = tx.commit() {
        restore(&saved);
        return Err(err.into());
    }
    Ok(())
}

/// Files whose next commit panics after the rename, so a test crashes between the file and the index
#[cfg(test)]
pub(crate) static CRASH_AFTER_RENAME: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Files whose next commit panics before the rename, after the claim and before the file changes
#[cfg(test)]
pub(crate) static CRASH_BEFORE_RENAME: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

#[cfg(test)]
fn crash_point(point: &Mutex<Vec<PathBuf>>, planned: &[Planned]) {
    let mut crash = point.lock().unwrap_or_else(PoisonError::into_inner);
    let before = crash.len();
    crash.retain(|path| planned.iter().all(|plan| &plan.path != path));
    if crash.len() < before {
        drop(crash);
        panic!("crash at a test crash point");
    }
}

pub(crate) fn write_files(files: &[Planned]) -> Result<Vec<Saved>> {
    let mut saved = Vec::new();
    for item in files {
        let prev = fs::read(&item.path).ok();
        let step = match &item.bytes {
            Some(bytes) => atomic_write(&item.path, bytes),
            None => {
                if item.path.exists() {
                    fs::remove_file(&item.path)
                        .with_context(|| format!("remove {}", item.path.display()))
                } else {
                    Ok(())
                }
            }
        };
        if let Err(err) = step {
            restore(&saved);
            return Err(err);
        }
        saved.push(Saved {
            path: item.path.clone(),
            prev,
        });
    }
    Ok(saved)
}

pub(crate) fn restore(saved: &[Saved]) {
    for item in saved.iter().rev() {
        match &item.prev {
            Some(bytes) => {
                let _ = atomic_write(&item.path, bytes);
            }
            None => {
                let _ = fs::remove_file(&item.path);
            }
        }
    }
}

/// Writes one note and indexes its file as an ingest does, so its row is the one a reindex gives.
/// `tx` is open on `db`, and the last argument is the idempotency key and the kind of the write
pub(super) fn commit_indexed(
    cx: &ApplyCx<'_>,
    (db, tx): (Db, Transaction<'_>),
    source: &Source,
    path: &str,
    redacted: &Redacted,
    (key, kind): (&str, &str),
) -> Result<ApplyOut> {
    let config = config(cx)?;
    let file = file_of(config, path)?;
    let saved = write_files(&[Planned {
        path: file.clone(),
        bytes: Some(redacted.text.as_bytes().to_vec()),
    }])?;
    let (index, personal): (&Connection, &Connection) = match db {
        Db::Index => (&tx, cx.personal),
        Db::Personal => (cx.index, &tx),
    };
    let indexed = index_paths(index, personal, config, source, &[file]).and_then(|embeds| {
        let row = load_by_path(&tx, path)?.context("the note has no row")?;
        let written = written_from(&row, db, row.rev, Vec::new());
        store_key(&tx, key, kind, &written)?;
        log_redactions(&tx, path, redacted)?;
        log_event(&tx, kind, &serde_json::to_string(&written)?)?;
        tx.commit()?;
        Ok((embeds, written))
    });
    match indexed {
        Ok((embeds, written)) => Ok(ApplyOut {
            result: Ok(written),
            embeds,
            changed: true,
        }),
        Err(err) => {
            restore(&saved);
            Err(err)
        }
    }
}

/**
 * Indexes each vault file in `paths` that changed on disk since the index saw it, then runs `write`.
 * The write then meets the file's own rev, scope and always flag, and a hand edit conflicts like any
 * other write. The rows commit first, so a refused write leaves the rev it names. The caller holds no
 * open transaction
 **/
pub(crate) fn caught_up(
    cx: &ApplyCx<'_>,
    paths: &[String],
    write: impl FnOnce() -> Result<ApplyOut>,
) -> Result<ApplyOut> {
    let config = config(cx)?;
    let mut fresh = Vec::new();
    let mut catch_up = || -> Result<()> {
        for path in paths {
            if !ahead(cx, config, path)? {
                continue;
            }

            let (name, _) = path.split_once('/').context("doc path has no source")?;
            let source = config
                .source(name)
                .with_context(|| format!("unknown source {name}"))?;
            fresh.extend(index_now(cx, source, &[file_of(config, path)?])?);
        }
        Ok(())
    };
    let caught = catch_up();
    // A row committed before a later path failed still needs its vectors
    let mut out = finish(caught.and_then(|()| write()));
    fresh.retain(|doc| !out.embeds.contains(doc));
    out.embeds.extend(fresh);
    Ok(out)
}

/// `caught_up` for the note a request names by id. A bad id, a missing note or one the caller may not
/// write is left for `write` to refuse
pub(crate) fn caught_up_doc(
    cx: &ApplyCx<'_>,
    (id, access): (&str, &Access),
    write: impl FnOnce() -> Result<ApplyOut>,
) -> Result<ApplyOut> {
    let config = config(cx)?;
    let path: Option<String> = match parse_doc_id(id) {
        Ok((db, id)) => pick(cx, db)
            .query_row("SELECT path FROM docs WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()?,
        Err(_) => None,
    };
    let paths: Vec<String> = path
        .into_iter()
        .filter(|path| ensure_writable(config, path).is_ok() && may_write(cx, access, path))
        .collect();
    caught_up(cx, &paths, write)
}

/// Whether the index holds the note and the caller may write it, so nobody else makes brain read the file
pub(crate) fn may_write(cx: &ApplyCx<'_>, access: &Access, path: &str) -> bool {
    [cx.index, cx.personal].iter().any(|conn| {
        conn.query_row(
            "SELECT scope, project FROM docs WHERE path = ?1",
            [path],
            |row| {
                let project: Option<String> = row.get(1)?;
                Ok(access.allows_write(&row.get::<_, String>(0)?, project.as_deref()))
            },
        )
        .unwrap_or(false)
    })
}

/// The file holds bytes no row was made from. A missing file has nothing to lose, so it is not ahead
pub(super) fn ahead(cx: &ApplyCx<'_>, config: &Config, path: &str) -> Result<bool> {
    let file = file_of(config, path)?;
    let bytes = match fs::read(&file) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        // The outer text is what an MCP client sees, so the path stays in the log
        Err(err) => {
            return Err(err)
                .with_context(|| format!("read {}", file.display()))
                .context("the note's file cannot be read");
        }
    };
    Ok(!indexed_as(cx.index, path, &bytes)? && !indexed_as(cx.personal, path, &bytes)?)
}

/// The row of `path` was made from these bytes
pub(super) fn indexed_as(conn: &Connection, path: &str, bytes: &[u8]) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM docs WHERE path = ?1 AND hash = ?2",
            params![path, sha256_hex(bytes)],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Refuses a write over a note the caller may not write, once `caught_up` ran. A file with no row in
/// the write's database is in another one or is not text. The answer tells nothing of the note
pub(super) fn gate(access: &Access, row: Option<&Row>, file: &Path) -> Result<()> {
    let Some(row) = row else {
        return if file.try_exists()? {
            Err(AclDeny.into())
        } else {
            Ok(())
        };
    };
    let project = row.project.as_deref();
    // A scope brain does not know narrowed the row, so the row says who may write
    let named = read_note(file)?.is_some_and(|old| {
        let named = split_and_parse(&old).0.scope;
        named.is_some_and(|named| !named.trim().is_empty())
    });
    if named && !access.allows_write(&row.scope, project) {
        return Err(AclDeny.into());
    }

    if row.always && !access.allows_admin(&row.scope, project) {
        return Err(WriteDeny("always-rule").into());
    }
    Ok(())
}

/// Whether the note itself says who may read it, in a name brain takes. Without it the row holds the
/// folder's scope or a guess, which can be wider than the owner meant
pub(super) fn names_scope(note: &str) -> bool {
    split_and_parse(note)
        .0
        .scope
        .is_some_and(|scope| Scope::parse_name(&scope).is_some())
}

/// The note's text, None when there is no file. Any other failed read is an error, never an empty note
pub(super) fn read_note(file: &Path) -> Result<Option<String>> {
    match fs::read_to_string(file) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("read {}", file.display())),
    }
}

pub(super) fn load_row(tx: &Transaction<'_>, id: i64) -> Result<Option<Row>> {
    tx.query_row(
        "SELECT id, path, rev, scope, project, status, created, always FROM docs WHERE id = ?1",
        [id],
        |row| {
            Ok(Row {
                id: row.get(0)?,
                path: row.get(1)?,
                rev: row.get(2)?,
                scope: row.get(3)?,
                project: row.get(4)?,
                status: row.get(5)?,
                created: row.get(6)?,
                always: row.get::<_, i64>(7)? != 0,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

pub(super) fn load_by_path(tx: &Transaction<'_>, path: &str) -> Result<Option<Row>> {
    let id: Option<i64> = tx
        .query_row("SELECT id FROM docs WHERE path = ?1", [path], |row| {
            row.get(0)
        })
        .optional()?;
    match id {
        Some(id) => load_row(tx, id),
        None => Ok(None),
    }
}

pub(crate) fn path_taken(conn: &Connection, path: &str) -> Result<bool> {
    let id: Option<i64> = conn
        .query_row("SELECT id FROM docs WHERE path = ?1", [path], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(id.is_some())
}

pub(super) fn vacant_path(
    (tx, other): (&Transaction<'_>, &Connection),
    config: &Config,
    canonical: &str,
) -> Result<String> {
    let (dir, file) = split_doc(canonical);
    let stem = file.trim_end_matches(".md");
    for n in 1..100 {
        let name = if n == 1 {
            format!("{stem}--proposal.md")
        } else {
            format!("{stem}--proposal-{n}.md")
        };
        let path = if dir.is_empty() {
            name
        } else {
            format!("{dir}/{name}")
        };
        if !path_taken(tx, &path)?
            && !path_taken(other, &path)?
            && !file_of(config, &path)?.try_exists()?
        {
            return Ok(path);
        }
    }
    bail!("no free path for {canonical}");
}

pub(crate) struct NewRow<'a> {
    pub(crate) path: &'a str,
    pub(crate) hash: &'a str,
    pub(crate) rev: i64,
    pub(crate) title: &'a str,
    pub(crate) doc_type: &'a str,
    pub(crate) scope: &'a str,
    pub(crate) project: Option<&'a str>,
    pub(crate) status: &'a str,
    pub(crate) created: Option<&'a str>,
    pub(crate) updated: Option<&'a str>,
    pub(crate) agent: Option<&'a str>,
    pub(crate) source: Option<&'a str>,
    pub(crate) name: Option<&'a str>,
    pub(crate) always: bool,
}

pub(crate) fn insert_doc(tx: &Transaction<'_>, doc: &NewRow<'_>) -> Result<i64> {
    tx.execute(
        "INSERT INTO docs (path, hash, rev, title, type, scope, project, status, created, updated, agent, source, name, always)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            doc.path,
            doc.hash,
            doc.rev,
            doc.title,
            doc.doc_type,
            doc.scope,
            doc.project,
            doc.status,
            doc.created,
            doc.updated,
            doc.agent,
            doc.source,
            doc.name,
            doc.always,
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

pub(crate) fn replace_body(
    tx: &Transaction<'_>,
    other: &Connection,
    db: Db,
    doc_id: i64,
    bytes: &[u8],
) -> Result<()> {
    let content = String::from_utf8_lossy(bytes);
    let parsed = parse("note.md", &content);
    props::store(tx, doc_id, &Props::of(&parsed))?;
    tx.execute("DELETE FROM links WHERE src = ?1", [doc_id])?;
    meta::store(tx, doc_id, &meta::meta_of(&parsed))?;
    db::replace_chunks(tx, doc_id, &db_chunks(&parsed))?;
    for link in &parsed.links {
        if link.kind != LinkKind::Wiki && is_external_link(&link.target) {
            continue;
        }
        let dst = resolve_link(tx, other, db, &link.target);
        tx.execute(INSERT_LINK, params![doc_id, dst, link.stored_kind()])?;
    }
    tasks::store(tx, doc_id, &Tasks::scan(&content, &parsed.tags))?;
    Ok(())
}

fn resolve_link(tx: &Transaction<'_>, other: &Connection, db: Db, target: &str) -> String {
    let target = target.trim().trim_end_matches(".md");
    if target.is_empty() {
        return "broken:".into();
    }
    if let Some(id) = lookup_name(tx, target) {
        return format!("{}:{id}", db.as_str());
    }
    let tail = target.rsplit('/').next().unwrap_or(target);
    if tail != target
        && let Some(id) = lookup_name(tx, tail)
    {
        return format!("{}:{id}", db.as_str());
    }
    let other_db = match db {
        Db::Index => Db::Personal,
        Db::Personal => Db::Index,
    };
    if let Some(id) = lookup_name_conn(other, target).or_else(|| lookup_name_conn(other, tail)) {
        return format!("{}:{id}", other_db.as_str());
    }
    format!("broken:{target}")
}

fn lookup_name(tx: &Transaction<'_>, name: &str) -> Option<i64> {
    tx.query_row(
        "SELECT id FROM docs WHERE name = ?1 AND status IN ('active', 'stale') ORDER BY id LIMIT 1",
        [name],
        |row| row.get(0),
    )
    .optional()
    .ok()
    .flatten()
}

fn lookup_name_conn(conn: &Connection, name: &str) -> Option<i64> {
    conn.query_row(
        "SELECT id FROM docs WHERE name = ?1 AND status IN ('active', 'stale') ORDER BY id LIMIT 1",
        [name],
        |row| row.get(0),
    )
    .optional()
    .ok()
    .flatten()
}

pub(crate) fn log_event(tx: &Transaction<'_>, kind: &str, payload: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO events (ts, kind, payload) VALUES (datetime('now'), ?1, ?2)",
        params![kind, payload],
    )?;
    Ok(())
}

pub(super) fn log_redactions(tx: &Transaction<'_>, path: &str, redacted: &Redacted) -> Result<()> {
    if redacted.rules.is_empty() {
        return Ok(());
    }
    log_event(tx, "redact", &redacted.payload(path))
}

pub(crate) fn log_ledger(
    tx: &Transaction<'_>,
    kind: &str,
    path: &str,
    payload: &str,
) -> Result<()> {
    tx.execute(
        "INSERT INTO ledger (ts, kind, path, payload) VALUES (datetime('now'), ?1, ?2, ?3)",
        params![kind, path, payload],
    )?;
    Ok(())
}

pub(super) fn ledger_body(id: &str, agent: &str, session: &str, reason: Option<&str>) -> String {
    serde_json::json!({
        "id": id,
        "agent": agent,
        "session": session,
        "reason": reason,
    })
    .to_string()
}

pub(super) fn written_from(row: &Row, db: Db, rev: i64, superseded: Vec<String>) -> Written {
    Written {
        id: doc_id(db, row.id),
        path: row.path.clone(),
        rev,
        status: row.status.clone(),
        scope: row.scope.clone(),
        project: row.project.clone(),
        superseded,
    }
}

pub(crate) fn doc_id(db: Db, id: i64) -> String {
    format!("{}:{id}", db.as_str())
}

pub(crate) fn parse_doc_id(id: &str) -> Result<(Db, i64)> {
    let (db, number) = match id.split_once(':') {
        Some((name, number)) => (
            Db::parse_name(name).ok_or_else(|| BadQuery(format!("unknown index in {id}")))?,
            number,
        ),
        None => (Db::Index, id),
    };
    let doc_id = number
        .parse()
        .map_err(|_| BadQuery(format!("{id} is not a doc id")))?;
    Ok((db, doc_id))
}

pub(super) fn config<'a>(cx: &'a ApplyCx<'_>) -> Result<&'a Config> {
    cx.config.context("writer has no vault")
}

pub(super) fn pick<'a>(cx: &'a ApplyCx<'_>, db: Db) -> &'a Connection {
    match db {
        Db::Index => cx.index,
        Db::Personal => cx.personal,
    }
}

pub(super) fn other<'a>(cx: &'a ApplyCx<'_>, db: Db) -> &'a Connection {
    match db {
        Db::Index => cx.personal,
        Db::Personal => cx.index,
    }
}

pub(super) fn db_for(scope: &str) -> Db {
    match scope {
        "personal" | "finance" => Db::Personal,
        _ => Db::Index,
    }
}

pub(super) fn parse_scope(scope: &str) -> Result<&str> {
    match scope {
        "global" | "project" | "personal" | "finance" => Ok(scope),
        other => Err(BadQuery(format!("unknown scope {other}")).into()),
    }
}

pub(crate) fn vault_source(config: &Config) -> Result<&Source> {
    config
        .sources
        .iter()
        .find(|source| !source.read_only && source.path == config.vault)
        .context("vault source is missing")
}

pub(super) fn note_rel(scope: &str, project: Option<&str>, name: &str) -> Result<String> {
    match scope {
        "global" => Ok(format!("global/{name}.md")),
        "project" => {
            let project = project.context("project is missing")?;
            Ok(format!("projects/{project}/memory/{name}.md"))
        }
        "personal" => Ok(format!("personal/{name}.md")),
        "finance" => Ok(format!("personal/finance/{name}.md")),
        other => Err(BadQuery(format!("unknown scope {other}")).into()),
    }
}

pub(crate) fn ensure_writable(config: &Config, doc_path: &str) -> Result<()> {
    let (name, rel) = doc_path.split_once('/').context("doc path has no source")?;
    if rel.split('/').any(|part| part.is_empty() || part == "..") {
        return Err(WriteDeny("read-only source").into());
    }
    let source = config
        .source(name)
        .with_context(|| format!("unknown source {name}"))?;
    if source.read_only {
        return Err(WriteDeny("read-only source").into());
    }
    let file = source.path.join(rel);
    if !file.starts_with(&config.vault) {
        return Err(WriteDeny("read-only source").into());
    }
    Ok(())
}

pub(crate) fn file_of(config: &Config, doc_path: &str) -> Result<PathBuf> {
    let (name, rel) = doc_path.split_once('/').context("doc path has no source")?;
    let source = config
        .source(name)
        .with_context(|| format!("unknown source {name}"))?;
    Ok(source.path.join(rel))
}

fn archived_doc_path(doc_path: &str, id: i64) -> String {
    let (dir, file) = split_doc(doc_path);
    let stem = file.trim_end_matches(".md");
    let name = format!("{stem}--{id}.md");
    if dir.is_empty() {
        name
    } else {
        format!("{dir}/{name}")
    }
}

fn split_doc(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some((dir, file)) => (dir, file),
        None => ("", path),
    }
}

pub(super) fn provenance(agent: &str, session: &str) -> String {
    format!("{agent}:session/{session}")
}

pub(super) fn check_token(value: &str, what: &str) -> Result<()> {
    if value.is_empty() || value.len() > 200 || value.chars().any(char::is_control) {
        return Err(BadQuery(format!("{what} is invalid")).into());
    }
    Ok(())
}

pub(crate) struct NoteText<'a> {
    pub(crate) name: &'a str,
    pub(crate) title: &'a str,
    pub(crate) doc_type: &'a str,
    pub(crate) scope: &'a str,
    pub(crate) project: Option<&'a str>,
    pub(crate) status: &'a str,
    pub(crate) always: bool,
    pub(crate) supersedes: &'a [String],
    pub(crate) source: Option<&'a str>,
    pub(crate) agent: Option<&'a str>,
    pub(crate) created: Option<&'a str>,
    pub(crate) updated: Option<&'a str>,
    pub(crate) body: &'a str,
}

pub(crate) fn render_note(note: &NoteText<'_>) -> String {
    let mut yaml = String::new();
    yaml.push_str(&key_line("name", note.name));
    yaml.push('\n');
    yaml.push_str(&key_line("title", note.title));
    yaml.push('\n');
    yaml.push_str(&key_line("type", note.doc_type));
    yaml.push('\n');
    yaml.push_str(&key_line("scope", note.scope));
    yaml.push('\n');
    if let Some(project) = note.project {
        yaml.push_str(&key_line("project", project));
        yaml.push('\n');
    }
    yaml.push_str(&key_line("status", note.status));
    yaml.push('\n');
    if note.always {
        yaml.push_str("always: true\n");
    }
    if !note.supersedes.is_empty() {
        let items = note
            .supersedes
            .iter()
            .map(|item| yaml_quote(item))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(yaml, "supersedes: [{items}]");
    }
    if let Some(source) = note.source {
        yaml.push_str(&key_line("source", source));
        yaml.push('\n');
    }
    if let Some(agent) = note.agent {
        yaml.push_str(&key_line("agent", agent));
        yaml.push('\n');
    }
    if let Some(created) = note.created {
        yaml.push_str(&key_line("created", created));
        yaml.push('\n');
    }
    if let Some(updated) = note.updated {
        yaml.push_str(&key_line("updated", updated));
        yaml.push('\n');
    }
    join_doc(&yaml, &ensure_trailing_nl(note.body))
}

pub(crate) fn rewrite(content: &str, sets: &[(&str, String)], body: Option<&str>) -> String {
    let (yaml, old_body) = match split_raw(content) {
        Some((yaml, body)) => (yaml.to_string(), body.to_string()),
        None => (String::new(), content.to_string()),
    };
    let mut lines: Vec<String> = yaml.lines().map(str::to_string).collect();
    if lines.is_empty() {
        let kept = carried(content);
        lines.extend(kept.iter().map(|(key, value)| format!("{key}: {value}")));
    }
    for (key, value) in sets {
        let line = key_line(key, value);
        if let Some(slot) = lines.iter_mut().find(|line| is_yaml_key(line, key)) {
            *slot = line;
        } else {
            lines.push(line);
        }
    }
    let mut yaml = lines.join("\n");
    if !yaml.ends_with('\n') {
        yaml.push('\n');
    }
    let body = body.unwrap_or(old_body.as_str());
    join_doc(&yaml, body)
}

pub(crate) fn body_of(content: &str) -> String {
    split_raw(content).map_or_else(|| content.to_string(), |(_, body)| body.to_string())
}

pub(crate) fn join_doc(yaml: &str, body: &str) -> String {
    let mut out = String::from("---\n");
    out.push_str(yaml);
    if !yaml.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("---\n");
    if !body.starts_with('\n') {
        out.push('\n');
    }
    out.push_str(body);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn key_line(key: &str, value: &str) -> String {
    if matches!(key, "always" | "pinned") && (value == "true" || value == "false") {
        return format!("{key}: {value}");
    }
    format!("{key}: {}", yaml_quote(value))
}

fn is_yaml_key(line: &str, key: &str) -> bool {
    let line = line.trim_start();
    line.strip_prefix(key)
        .is_some_and(|rest| rest.starts_with(':'))
}

pub(crate) fn yaml_quote(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && !matches!(
            value,
            "true" | "false" | "null" | "yes" | "no" | "on" | "off"
        );
    if plain {
        return value.to_string();
    }
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
    )
}

pub(crate) fn ensure_trailing_nl(body: &str) -> String {
    let mut body = body.trim_end_matches(['\n', '\r']).to_string();
    body.push('\n');
    body
}

/// The body with the section replaced, or with a new section at its end when it has none of that name
pub(super) fn put_section(body: &str, section: &str, text: &str) -> Result<String> {
    let section = section.trim();
    if section.starts_with('^') {
        return Err(
            BadQuery("edit takes a heading, not a ^id. Name the heading above it".into()).into(),
        );
    }

    // The parser says what is a heading, since a `#` line in a listed code block or in HTML is none
    let named = section::headings(body)
        .into_iter()
        .filter_map(|heading| {
            let offset = line_start(body, heading.range.start);
            let (level, text) = parse_atx_heading(body[offset..].lines().next()?)?;
            Some(Heading {
                offset,
                level,
                text: text.to_string(),
            })
        })
        .collect::<Vec<_>>();
    if let Some(index) = named_heading(body, &named, section) {
        return Ok(replace_section(body, &named[index], text));
    }

    // Underlined, or in a quote or a list, where the end of its text is not clear
    if section::headings(body)
        .iter()
        .any(|heading| same_text(&heading.text, section))
    {
        return Err(BadQuery(format!(
            "the heading {section:?} is not a plain # heading, so replace the whole body instead"
        ))
        .into());
    }

    if bare_heading(section).trim_matches('#').trim().is_empty() {
        return Err(BadQuery("section is not a heading".into()).into());
    }

    let name = bare_heading(section)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut out = body.trim_end().to_string();
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    let _ = write!(out, "## {name}\n\n{}\n", text.trim_matches('\n'));
    Ok(out)
}

/**
 * A match overwrites text, so it is stricter than the one of `get`: the text as written, without its
 * case, or as a page shows it, then the slug when a slug was asked, then `A#B` with B under A
 **/
fn named_heading(body: &str, found: &[Heading], section: &str) -> Option<usize> {
    let bare = bare_heading(section);
    let shown = || {
        let offsets = section::headings(body)
            .into_iter()
            .filter(|heading| same_text(&heading.text, bare))
            .map(|heading| heading.range.start)
            .collect::<Vec<_>>();
        found
            .iter()
            .position(|heading| offsets.contains(&heading.offset))
    };
    let slug = || {
        (bare.contains('-') && section::slugify(bare) == bare)
            .then(|| {
                found
                    .iter()
                    .position(|heading| section::slugify(&heading.text) == bare)
            })
            .flatten()
    };
    let under = || {
        let (above, last) = bare.rsplit_once('#')?;
        let above = above.rsplit('#').next().unwrap_or(above).trim();
        found.iter().position(|heading| {
            let path = heading_path_at(found, heading.offset);
            let parents = path.split_last().map_or(&[][..], |(_, parents)| parents);
            same_text(&heading.text, last.trim())
                && parents.iter().any(|parent| same_text(parent, above))
        })
    };
    found
        .iter()
        .position(|heading| heading.text == section)
        .or_else(|| {
            found
                .iter()
                .position(|heading| same_text(&heading.text, bare))
        })
        .or_else(shown)
        .or_else(slug)
        .or_else(under)
}

/// `## Setup` as `Setup`, and `C#` or `#tag` as they are
fn bare_heading(section: &str) -> &str {
    parse_atx_heading(section).map_or(section, |_| section.trim_start_matches('#').trim())
}

fn same_text(left: &str, right: &str) -> bool {
    !right.is_empty() && left.to_lowercase() == right.to_lowercase()
}

/// Where a markdown parser ends the section. It sees an underlined heading, and a code fence that opens
/// on a list line, which hides every later heading from the line scan
fn parsed_end(body: &str, after: usize, level: u8) -> usize {
    section::headings(body)
        .into_iter()
        .filter(|next| next.level <= level && next.range.start >= after)
        .map(|next| {
            let line = line_start(body, next.range.start);
            (line, &body[line..next.range.start])
        })
        .find(|(_, before)| before.trim().is_empty())
        .map_or(body.len(), |(line, _)| line)
}

fn line_start(body: &str, at: usize) -> usize {
    body[..at].rfind('\n').map_or(0, |before| before + 1)
}

fn replace_section(body: &str, heading: &Heading, replacement: &str) -> String {
    let after_heading = body[heading.offset..]
        .find('\n')
        .map_or(body.len(), |i| heading.offset + i + 1);
    // An indented `#` line can be a comment in a listed code block, so only the parser can end on one
    let end = headings(body)
        .into_iter()
        .filter(|next| next.offset > heading.offset && next.level <= heading.level)
        .find(|next| !body[next.offset..].starts_with(' '))
        .map_or(body.len(), |next| next.offset)
        .min(parsed_end(body, after_heading, heading.level));
    let middle = replacement.trim_matches('\n');
    let mut out = String::new();
    out.push_str(&body[..after_heading]);
    if !middle.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
        out.push_str(middle);
        out.push('\n');
    }
    if end < body.len() {
        if !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str(body[end..].trim_start_matches('\n'));
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn is_external_link(target: &str) -> bool {
    target.contains("://") || target.starts_with("mailto:")
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

// The archive write and the old-file delete are one plan. remember_in builds both.
pub(super) fn push_archive_and_delete(
    planned: &mut Vec<Planned>,
    config: &Config,
    old_path: &str,
    archived: Planned,
) -> Result<()> {
    let old = file_of(config, old_path)?;
    let same = archived.path == old;
    planned.push(archived);
    if !same {
        planned.push(Planned {
            path: old,
            bytes: None,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {

    use super::put_section;
    use crate::store::errors::BadQuery;

    fn put(body: &str, section: &str) -> String {
        put_section(body, section, "\nnew text\n").unwrap()
    }

    #[test]
    fn a_replaced_section_leaves_the_rest() {
        let body = "# Title\n\n## Keep\n\nstay\n\n## Change\n\nold\n";
        let next = put(body, "Change");
        assert_eq!(
            next,
            "# Title\n\n## Keep\n\nstay\n\n## Change\n\nnew text\n"
        );
        for same in ["## change", " CHANGE ", "Title#Change"] {
            assert_eq!(put(body, same), next, "{same}");
        }
        // Both hid the end of the section, and the text after it was lost
        for (old, after) in [
            ("1. ```sh\n   run\n   ```\n2. done", "## Next\n\nprecious\n"),
            ("old", "Other\n=====\n\nprecious\n"),
            ("old", "  ## Indented\n\nprecious\n"),
            // A comment in a listed code block ended the section and left a stray fence
            (
                "1. ```sh\n   # install\n   run\n   ```",
                "## Next\n\nprecious\n",
            ),
        ] {
            let body = format!("## Steps\n\n{old}\n\n{after}");
            assert_eq!(
                put(&body, "Steps"),
                format!("## Steps\n\nnew text\n\n{after}")
            );
        }
        // The parser hides a heading in HTML, and its text stays
        assert_eq!(
            put(
                "## Steps\n\n<div>\n## Hidden\n</div>\n\nprecious\n",
                "Steps"
            ),
            "## Steps\n\nnew text\n\n## Hidden\n</div>\n\nprecious\n"
        );
        // A heading in a quote or a list is text of the section
        for inner in ["> ## Quoted\n> said", "- ## Item\n  more"] {
            let body = format!("## Steps\n\nold\n\n{inner}\n\ntail\n\n## Next\n\nstay\n");
            assert_eq!(
                put(&body, "Steps"),
                "## Steps\n\nnew text\n\n## Next\n\nstay\n"
            );
        }
    }

    #[test]
    fn a_heading_is_found_by_its_text_its_slug_or_its_parent() {
        let body = "# A\n\n## Steps\n\none\n\n# B\n\n## Steps\n\ntwo\n\n## See [the plan](x.md)\n\nthree\n";
        for (section, gone) in [
            ("Steps", "one"),
            ("B#Steps", "two"),
            ("See [the plan](x.md)", "three"),
            ("See the plan", "three"),
            ("see-the-planxmd", "three"),
        ] {
            let next = put(body, section);
            assert_eq!(next.matches("new text").count(), 1, "{section}");
            for word in ["one", "two", "three"] {
                assert_eq!(next.contains(word), word != gone, "{section}: {next}");
            }
        }
    }

    #[test]
    fn a_line_that_is_no_heading_is_never_edited_as_one() {
        for hidden in [
            "1. ```sh\n   # build\n   make\n   ```\n2. precious\n",
            "<!--\n## Build\nold\n-->\n\nprecious\n",
        ] {
            let body = format!("## Steps\n\n{hidden}\n## Next\n\nkeep\n");
            assert_eq!(
                put(&body, "build"),
                format!("{body}\n## build\n\nnew text\n")
            );
            // The real heading of that name is the one replaced
            assert_eq!(
                put(&format!("{body}\n## Build\n\nold\n"), "build"),
                format!("{body}\n## Build\n\nnew text\n")
            );
        }
    }

    /// `get` finds a near name, and an edit of one would lose the text of another section
    #[test]
    fn a_near_name_never_replaces_another_section() {
        for (section, heading) in [
            ("C# notes", "## Notes"),
            ("C++", "## C"),
            ("c", "## C++"),
            ("C#", "## 🎉"),
            ("Zzz#Steps", "# A\n\n## Steps"),
            ("Next steps!", "## Next steps"),
        ] {
            let body = format!("{heading}\n\nprecious\n");
            assert_eq!(
                put(&body, section),
                format!("{body}\n## {section}\n\nnew text\n")
            );
        }
        assert_eq!(put("", "### Two\nlines"), "## Two lines\n\nnew text\n");
    }

    #[test]
    fn a_place_an_edit_cannot_replace_is_named_and_nothing_is_written_twice() {
        for (section, body) in [
            ("^abc", "one ^abc\n"),
            ("##", "one\n"),
            ("Setext", "Setext\n------\n\nold\n"),
            ("Quoted", "> ## Quoted\n> said\n"),
        ] {
            assert!(
                put_section(body, section, "new")
                    .unwrap_err()
                    .is::<BadQuery>(),
                "{section}"
            );
        }
    }
}
