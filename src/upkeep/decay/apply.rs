use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Output};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use super::{Fact, Move, vault_file};
use crate::clock::{format_day, today};
use crate::config::Config;
use crate::store::db::{self, ApplyCx, INSERT_LINK, Written};
use crate::store::errors::BadQuery;
use crate::store::index::{db_chunks, sha256_hex};
use crate::store::jobs::Run;
use crate::store::sqlite::Db;
use crate::text::frontmatter::{split_raw, upsert_fields};
use crate::text::props::Props;
use crate::upkeep::report::mode_line;
use crate::{
    LinkKind, parse,
    text::{props, redact},
    vault::purge,
};

#[derive(Serialize, Deserialize)]
struct LedgerMove {
    id: String,
    path: String,
    from: String,
    to: String,
    reason: String,
}

struct Planned {
    path: PathBuf,
    bytes: Option<Vec<u8>>,
}

struct Saved {
    path: PathBuf,
    prev: Option<Vec<u8>>,
}

/// Commits the moves whose note is as planned, and returns them. A note edited since waits a day
pub(super) fn apply_moves(
    cx: &ApplyCx<'_>,
    moves: &[(Fact, Move)],
    day: &str,
) -> Result<Vec<Move>> {
    let index_tx = cx.index.unchecked_transaction()?;
    let personal_tx = cx.personal.unchecked_transaction()?;
    let mut planned = Vec::new();
    let mut applied = Vec::new();
    for (fact, next) in moves {
        let Some(file) = fact.file.clone() else {
            continue;
        };
        let tx = match fact.db {
            Db::Index => &index_tx,
            Db::Personal => &personal_tx,
        };
        if !as_planned(tx, fact, &file)? {
            continue;
        }

        applied.push(next.clone());
        if next.to == "pruned" {
            tx.execute("DELETE FROM docs WHERE id = ?1", [fact.doc_id])?;
            let broken = format!("broken:{}", fact.path);
            retarget(&index_tx, &fact.id, &broken)?;
            retarget(&personal_tx, &fact.id, &broken)?;
            log_ledger(tx, "prune", &fact.path, &ledger_json(next)?)?;
            planned.push(Planned {
                path: file,
                bytes: None,
            });
            continue;
        }
        let content = rewrite_note(&fact.raw, &next.to, day);
        let bytes = content.into_bytes();
        let hash = sha256_hex(&bytes);
        let rev = fact.rev + 1;
        tx.execute(
            "UPDATE docs SET hash = ?1, rev = ?2, status = ?3 WHERE id = ?4",
            params![hash, rev, next.to, fact.doc_id],
        )?;
        log_ledger(tx, "decay", &fact.path, &ledger_json(next)?)?;
        planned.push(Planned {
            path: file,
            bytes: Some(bytes),
        });
    }
    if applied.is_empty() {
        return Ok(applied);
    }

    let summary = serde_json::to_string(&applied)?;
    index_tx.execute(
        "INSERT INTO events (ts, kind, payload) VALUES (datetime('now'), 'decay', ?1)",
        [summary],
    )?;
    let saved = write_files(&planned)?;
    if let Err(err) = index_tx.commit() {
        restore_files(&saved);
        return Err(err.into());
    }
    if let Err(err) = personal_tx.commit() {
        restore_files(&saved);
        return Err(err.into());
    }
    Ok(applied)
}

/// The row and the file are the ones the plan read, and the row was made from that file. A prune would
/// delete a hand edit the index has not seen, and any other move would hide it from the next ingest
fn as_planned(conn: &Connection, fact: &Fact, file: &Path) -> Result<bool> {
    let row: Option<(i64, String)> = conn
        .query_row(
            "SELECT rev, hash FROM docs WHERE id = ?1",
            [fact.doc_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row == Some((fact.rev, sha256_hex(fact.raw.as_bytes())))
        && fs::read_to_string(file).is_ok_and(|raw| raw == fact.raw))
}

fn retarget(tx: &Transaction<'_>, from: &str, to: &str) -> Result<()> {
    tx.execute(
        "UPDATE OR IGNORE links SET dst = ?1 WHERE dst = ?2",
        params![to, from],
    )?;
    tx.execute("DELETE FROM links WHERE dst = ?1", [from])?;
    Ok(())
}

fn log_ledger(tx: &Transaction<'_>, kind: &str, path: &str, payload: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO ledger (ts, kind, path, payload) VALUES (datetime('now'), ?1, ?2, ?3)",
        params![kind, path, payload],
    )?;
    Ok(())
}

fn ledger_json(next: &Move) -> Result<String> {
    Ok(serde_json::to_string(&LedgerMove {
        id: next.id.clone(),
        path: next.path.clone(),
        from: next.from.clone(),
        to: next.to.clone(),
        reason: next.reason.clone(),
    })?)
}

pub(super) fn restore_in(cx: &ApplyCx<'_>, id: &str) -> Result<Written> {
    let config = cx.config.context("writer has no vault")?;
    let (db, doc_id) = parse_doc_id(id)?;
    let conn = match db {
        Db::Index => cx.index,
        Db::Personal => cx.personal,
    };
    if let Some(row) = load_restore_row(conn, doc_id)? {
        if row.status == "superseded" {
            bail!("{id} is superseded");
        }
        if let Some(file) = vault_file(config, &row.path)
            && file.is_file()
        {
            if row.status == "active" {
                return Ok(written_row(db, &row));
            }
            return reactivate(cx, db, &row, &file);
        }
        return restore_git(cx, config, id, &row.path);
    }
    let path = ledger_path(cx.index, id)?
        .or(ledger_path(cx.personal, id)?)
        .with_context(|| format!("no pruned note {id}"))?;
    restore_git(cx, config, id, &path)
}

struct RestoreRow {
    id: i64,
    path: String,
    rev: i64,
    scope: String,
    project: Option<String>,
    status: String,
}

fn load_restore_row(conn: &Connection, id: i64) -> Result<Option<RestoreRow>> {
    conn.query_row(
        "SELECT id, path, rev, scope, project, status FROM docs WHERE id = ?1",
        [id],
        |row| {
            Ok(RestoreRow {
                id: row.get(0)?,
                path: row.get(1)?,
                rev: row.get(2)?,
                scope: row.get(3)?,
                project: row.get(4)?,
                status: row.get(5)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

fn written_row(db: Db, row: &RestoreRow) -> Written {
    Written {
        id: format!("{}:{}", db.as_str(), row.id),
        path: row.path.clone(),
        rev: row.rev,
        status: row.status.clone(),
        scope: row.scope.clone(),
        project: row.project.clone(),
        superseded: Vec::new(),
    }
}

fn reactivate(cx: &ApplyCx<'_>, db: Db, row: &RestoreRow, file: &Path) -> Result<Written> {
    let old = fs::read_to_string(file).with_context(|| format!("read {}", file.display()))?;
    let day = format_day(today());
    let content = rewrite_note(&old, "active", &day);
    let bytes = content.into_bytes();
    let hash = sha256_hex(&bytes);
    let rev = row.rev + 1;
    let tx = match db {
        Db::Index => cx.index.unchecked_transaction()?,
        Db::Personal => cx.personal.unchecked_transaction()?,
    };
    tx.execute(
        "UPDATE docs SET hash = ?1, rev = ?2, status = 'active' WHERE id = ?3",
        params![hash, rev, row.id],
    )?;
    let written = Written {
        status: "active".into(),
        rev,
        ..written_row(db, row)
    };
    log_ledger(
        &tx,
        "restore",
        &row.path,
        &serde_json::json!({
            "id": written.id,
            "path": row.path,
            "from": row.status,
            "to": "active",
            "reason": "restore",
        })
        .to_string(),
    )?;
    tx.execute(
        "INSERT INTO uses (ts, path, kind) VALUES (datetime('now'), ?1, 'restore')",
        [&row.path],
    )
    .ok();
    let saved = write_files(&[Planned {
        path: file.to_path_buf(),
        bytes: Some(bytes),
    }])?;
    if let Err(err) = tx.commit() {
        restore_files(&saved);
        return Err(err.into());
    }
    Ok(written)
}

fn restore_git(cx: &ApplyCx<'_>, config: &Config, id: &str, path: &str) -> Result<Written> {
    let rel = path.split_once('/').context("doc path has no source")?.1;
    let text =
        git_file(&config.vault, rel).with_context(|| format!("git has no copy of {path}"))?;
    let content = rewrite_note(&text, "active", &format_day(today()));
    let redacted = redact::redact(&content).text;
    let parsed = parse(Path::new(path), &redacted);
    let bytes = content.into_bytes();
    let hash = sha256_hex(&bytes);
    let file = vault_file(config, path).with_context(|| format!("{path} is not in the vault"))?;
    if file.try_exists()? {
        bail!("{path} holds another note now, move it first");
    }

    let scope = parsed.scope.clone().unwrap_or_else(|| "global".into());
    let db = match scope.as_str() {
        "personal" | "finance" => Db::Personal,
        _ => Db::Index,
    };
    let (tx, other): (_, &Connection) = match db {
        Db::Index => (cx.index.unchecked_transaction()?, cx.personal),
        Db::Personal => (cx.personal.unchecked_transaction()?, cx.index),
    };
    let existing: Option<i64> = tx
        .query_row("SELECT id FROM docs WHERE path = ?1", [path], |row| {
            row.get(0)
        })
        .optional()?;
    let title = parsed.title.clone();
    let doc_type = parsed.doc_type.clone().unwrap_or_else(|| "doc".into());
    let project = parsed.project.clone();
    let name = parsed.name;
    let now = format_day(today());
    let doc_id = if let Some(doc_id) = existing {
        let rev: i64 = tx.query_row("SELECT rev FROM docs WHERE id = ?1", [doc_id], |row| {
            row.get(0)
        })?;
        tx.execute(
            "UPDATE docs SET hash = ?1, rev = ?2, title = ?3, type = ?4, scope = ?5, project = ?6,
             status = 'active', updated = ?7, name = ?8 WHERE id = ?9",
            params![
                hash,
                rev + 1,
                title,
                doc_type,
                scope,
                project,
                now,
                name,
                doc_id
            ],
        )?;
        doc_id
    } else {
        tx.execute(
            "INSERT INTO docs (path, hash, rev, title, type, scope, project, status, created, updated, name, always)
             VALUES (?1, ?2, 1, ?3, ?4, ?5, ?6, 'active', ?7, ?7, ?8, 0)",
            params![path, hash, title, doc_type, scope, project, now, name],
        )?;
        tx.last_insert_rowid()
    };
    replace_body(&tx, other, db, doc_id, redacted.as_bytes())?;
    let written = Written {
        id: format!("{}:{doc_id}", db.as_str()),
        path: path.to_string(),
        rev: 1,
        status: "active".into(),
        scope,
        project,
        superseded: Vec::new(),
    };
    log_ledger(
        &tx,
        "restore",
        path,
        &serde_json::json!({
            "id": id,
            "path": path,
            "from": "pruned",
            "to": "active",
            "reason": "restore from git",
        })
        .to_string(),
    )?;
    let saved = write_files(&[Planned {
        path: file,
        bytes: Some(bytes),
    }])?;
    if let Err(err) = tx.commit() {
        restore_files(&saved);
        return Err(err.into());
    }
    Ok(written)
}

/// The path of the newest prune of `id`. A purge after it means the owner wanted it gone for good
fn ledger_path(conn: &Connection, id: &str) -> Result<Option<String>> {
    let mut stmt = conn
        .prepare("SELECT kind, payload FROM ledger WHERE kind IN ('prune', ?1) ORDER BY id DESC")?;
    let rows = stmt.query_map([purge::LEDGER_KIND], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (kind, payload) = row?;
        if kind == purge::LEDGER_KIND {
            let purged = serde_json::from_str::<serde_json::Value>(&payload)
                .is_ok_and(|line| line["id"] == id);
            if purged {
                bail!("{id} was purged, and brain never restores a purged note");
            }
            continue;
        }

        if let Ok(row) = serde_json::from_str::<LedgerMove>(&payload)
            && row.id == id
        {
            return Ok(Some(row.path));
        }
    }
    Ok(None)
}

fn replace_body(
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
    db::replace_chunks(tx, doc_id, &db_chunks(&parsed))?;
    for link in &parsed.links {
        if link.kind != LinkKind::Wiki && link.target.contains("://") {
            continue;
        }
        let dst = resolve_link(tx, other, db, &link.target);
        tx.execute(INSERT_LINK, params![doc_id, dst, link.stored_kind()])?;
    }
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

/// Returns the report's path, empty when there is nothing to report
pub(super) fn write_report(
    config: &Config,
    date: &str,
    run: Run,
    moves: &[Move],
) -> Result<String> {
    let path = config.vault.join("inbox").join(format!("decay-{date}.md"));
    if moves.is_empty() {
        return Ok(String::new());
    }

    let bytes = report_markdown(date, run, moves).into_bytes();
    atomic_write(&path, &bytes)?;
    Ok(path.display().to_string())
}

fn report_markdown(date: &str, run: Run, moves: &[Move]) -> String {
    let mut body = format!("# Decay {date}\n\n{}\n\n", mode_line(run));
    for next in moves {
        let _ = writeln!(
            body,
            "- `{}` `{}` {} -> {}: {}",
            next.id, next.path, next.from, next.to, next.reason
        );
    }
    format!(
        "---\nname: decay-{date}\ntitle: Decay {date}\ntype: doc\nscope: global\nstatus: active\n---\n\n{body}"
    )
}

pub(super) fn rewrite_note(content: &str, to: &str, day: &str) -> String {
    let mut pairs = vec![("status", to)];
    if to == "stale" {
        pairs.push(("stale_since", day));
    }
    if to == "archived" {
        pairs.push(("status_at", day));
    }
    let mut out = upsert_fields(content, &pairs);
    if to != "stale" {
        out = drop_key(&out, "stale_since");
    }
    if to != "archived" {
        out = drop_key(&out, "status_at");
    }
    out
}

fn drop_key(content: &str, key: &str) -> String {
    let Some((yaml, body)) = split_raw(content) else {
        return content.to_string();
    };
    let mut kept = String::new();
    for line in yaml.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\n', '\r']);
        if is_yaml_key(trimmed, key) {
            continue;
        }
        kept.push_str(line);
    }
    join_doc(&kept, body)
}

fn is_yaml_key(line: &str, key: &str) -> bool {
    if line.starts_with(' ') || line.starts_with('\t') {
        return false;
    }
    line == key || line.starts_with(&format!("{key}:"))
}

fn join_doc(yaml: &str, body: &str) -> String {
    let mut out = String::from("---\n");
    out.push_str(yaml);
    if !yaml.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("---\n");
    if !body.is_empty() && !body.starts_with('\n') {
        out.push('\n');
    }
    out.push_str(body);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn parse_doc_id(id: &str) -> Result<(Db, i64)> {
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

fn git_file(vault: &Path, rel: &str) -> Result<String> {
    let log = git(vault, &["log", "-n", "30", "--pretty=format:%H", "--", rel])?;
    if !log.status.success() {
        bail!("git log: {}", String::from_utf8_lossy(&log.stderr).trim());
    }
    let text = String::from_utf8_lossy(&log.stdout);
    for commit in text.split_whitespace() {
        let spec = format!("{commit}:{rel}");
        let show = git(vault, &["show", &spec])?;
        if show.status.success() {
            return String::from_utf8(show.stdout).context("git blob is not utf-8");
        }
    }
    bail!("git has no copy of {rel}");
}

fn git(vault: &Path, args: &[&str]) -> Result<Output> {
    Command::new("git")
        .arg("-C")
        .arg(vault)
        .args(args)
        .env("GIT_PAGER", "cat")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .context("run git")
}

fn write_files(files: &[Planned]) -> Result<Vec<Saved>> {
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
            restore_files(&saved);
            return Err(err);
        }
        saved.push(Saved {
            path: item.path.clone(),
            prev,
        });
    }
    Ok(saved)
}

fn restore_files(saved: &[Saved]) {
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

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("note.md");
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", process::id()));
    let write = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .with_context(|| format!("open {}", tmp.display()))?;
        Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path).with_context(|| format!("rename {}", path.display()))?;
        if let Some(parent) = path.parent()
            && let Ok(dir) = File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if write.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write
}
