use std::fmt::Write as _;
use std::path::Path;
use std::{fs, slice};

use anyhow::{Context, Result};
use rusqlite::{Transaction, params};

use super::files::{
    body_of, caught_up, check_token, commit_files, commit_indexed, config, doc_id,
    ensure_trailing_nl, ensure_writable, file_of, ledger_body, load_by_path, load_row, log_event,
    log_ledger, log_redactions, other, parse_doc_id, pick, provenance, read_note, refuse_elsewhere,
    replace_body, replace_section, rewrite, sha256_hex, vault_source, written_from,
};
use super::keys::{Grant, cached, replay_out, store_key};
use super::{Conflict, Edit, Forget, MemoryFile, Planned, Row, WriteDeny, mark};
use crate::config::{Config, is_note_name};
use crate::store::acl::{Access, AclDeny};
use crate::store::db::{ApplyCx, ApplyOut, Written};
use crate::store::errors::{BadQuery, DocMissing, check_slug};
use crate::store::sqlite::Db;
use crate::text::frontmatter::upsert_fields;
use crate::{
    clock, parse,
    text::{frontmatter, redact},
};

pub(super) fn edit_in(cx: &ApplyCx<'_>, req: &Edit, access: &Access) -> Result<ApplyOut> {
    check_token(&req.agent, "agent")?;
    check_token(&req.session, "session")?;
    check_token(&req.idempotency_key, "idempotency_key")?;
    if req.body.trim().is_empty() {
        return Err(BadQuery("body is empty".into()).into());
    }
    let (db, doc_id_num) = parse_doc_id(&req.id)?;
    let config = config(cx)?;
    let tx = pick(cx, db).unchecked_transaction()?;
    if let Some(written) = cached(&tx, &req.idempotency_key, access, Grant::Write)? {
        return Ok(replay_out(written));
    }
    let row = load_row(&tx, doc_id_num)?.ok_or_else(|| DocMissing(req.id.clone()))?;
    ensure_writable(config, &row.path)?;
    if !access.allows_write(&row.scope, row.project.as_deref()) {
        return Err(AclDeny.into());
    }
    if row.always && !access.allows_admin(&row.scope, row.project.as_deref()) {
        return Err(WriteDeny("always-rule").into());
    }
    if row.rev != req.rev && req.spooled {
        let section = req
            .section
            .as_deref()
            .filter(|section| !section.is_empty())
            .map_or("the whole body".to_string(), |section| {
                format!("section {section:?}")
            });
        let parked = Parked {
            key: &req.idempotency_key,
            kind: "edit",
            agent: &req.agent,
            session: &req.session,
            why: format!(
                "An edit of {section} in [[{}]] was written at rev {}, and the note is at rev {}.",
                row.path, req.rev, row.rev
            ),
            body: &req.body,
        };
        return park(config, tx, db, &row, &parked);
    }

    if row.rev != req.rev {
        return Err(Conflict { rev: row.rev }.into());
    }
    let file = file_of(config, &row.path)?;
    let old = fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
    let body = body_of(&old);
    let new_body = if req.force {
        ensure_trailing_nl(&req.body)
    } else {
        let section = req
            .section
            .as_deref()
            .filter(|section| !section.is_empty())
            .ok_or_else(|| BadQuery("section is missing".into()))?;
        replace_section(&body, section, &req.body)
            .ok_or_else(|| BadQuery("section not found".into()))?
    };
    let now = clock::now_utc();
    let source_ref = provenance(&req.agent, &req.session);
    let content = rewrite(
        &old,
        &[
            ("updated", now.clone()),
            ("agent", req.agent.clone()),
            ("source", source_ref.clone()),
        ],
        Some(&new_body),
    );
    let mut redacted = redact::redact(&content);
    redacted.text = mark::restamp(&old, redacted.text);
    let bytes = redacted.text.as_bytes().to_vec();
    let hash = sha256_hex(&bytes);
    let rev = row.rev + 1;
    tx.execute(
        "UPDATE docs SET hash = ?1, rev = ?2, updated = ?3, agent = ?4, source = ?5 WHERE id = ?6",
        params![hash, rev, now, req.agent, source_ref, row.id],
    )?;
    replace_body(&tx, other(cx, db), db, row.id, &bytes)?;
    let written = written_from(&row, db, rev, Vec::new());
    store_key(&tx, &req.idempotency_key, "edit", &written)?;
    log_redactions(&tx, &row.path, &redacted)?;
    log_event(&tx, "edit", &serde_json::to_string(&written)?)?;
    commit_files(
        tx,
        None,
        &[Planned {
            path: file,
            bytes: Some(bytes),
        }],
    )?;
    Ok(ApplyOut {
        result: Ok(written),
        embeds: vec![(db, row.id)],
        changed: true,
    })
}

/**
 * A spooled edit was written against a rev that moved on while brain was down. Nothing overwrites
 * a note silently, so its body waits in the inbox as a note that names the target and the
 * conflict. The key stores the result, so a second flush of the same edit adds no second note
 **/
fn park(
    config: &Config,
    tx: Transaction<'_>,
    db: Db,
    row: &Row,
    parked: &Parked<'_>,
) -> Result<ApplyOut> {
    let (path, note) = conflict_note(config, row, parked);
    let written = Written {
        id: doc_id(db, row.id),
        path,
        rev: row.rev,
        status: "conflict".into(),
        scope: row.scope.clone(),
        project: row.project.clone(),
        superseded: Vec::new(),
    };
    store_key(&tx, parked.key, parked.kind, &written)?;
    log_event(&tx, "conflict", &serde_json::to_string(&written)?)?;
    commit_files(tx, None, &[note])?;
    Ok(ApplyOut {
        result: Ok(written),
        embeds: Vec::new(),
        changed: true,
    })
}

/// The inbox note that holds a text the note at `row` did not take, with its path in the vault
pub(super) fn conflict_note(config: &Config, row: &Row, parked: &Parked<'_>) -> (String, Planned) {
    let name = format!("conflict-{}.md", &sha256_hex(parked.key.as_bytes())[..16]);
    let yaml = frontmatter::yaml_scalar;
    let mut text = format!(
        "---\ntitle: {}\nscope: {}\n",
        yaml(&format!("Conflict on {}", row.path)),
        yaml(&row.scope)
    );
    if let Some(project) = &row.project {
        let _ = writeln!(text, "project: {}", yaml(project));
    }
    let _ = write!(
        text,
        "conflict_target: {}\nconflict_rev: {}\nagent: {}\nsource: {}\n---\n\n{} Merge it by hand.\n\n{}",
        yaml(&row.path),
        row.rev,
        yaml(parked.agent),
        yaml(&provenance(parked.agent, parked.session)),
        parked.why,
        ensure_trailing_nl(parked.body)
    );
    let planned = Planned {
        path: config.vault.join("inbox").join(&name),
        bytes: Some(redact::redact(&text).text.into_bytes()),
    };
    (format!("inbox/{name}"), planned)
}

/// A write `park` keeps in the inbox, and why it could not land
pub(super) struct Parked<'a> {
    pub(super) key: &'a str,
    pub(super) kind: &'a str,
    pub(super) agent: &'a str,
    pub(super) session: &'a str,
    pub(super) why: String,
    pub(super) body: &'a str,
}

/// The note `brain import claude-memory` and `brain save` make of one memory file
pub(crate) struct MemoryNote {
    /// The note's path inside the vault
    pub(crate) rel: String,
    pub(crate) scope: &'static str,
    pub(crate) source: String,
    pub(crate) text: String,
}

pub(crate) fn memory_note(encoded: &str, name: &str, repo: &str, text: &str) -> MemoryNote {
    let (rel, scope) = if is_user(text, Path::new(name)) {
        (format!("global/{name}"), "global")
    } else {
        (format!("projects/{repo}/memory/{name}"), "project")
    };
    let source = format!("claude:memory/{encoded}/{name}");
    let text = upsert_fields(
        text,
        &[
            ("scope", scope),
            ("project", repo),
            ("source", &source),
            ("agent", "claude"),
        ],
    );
    MemoryNote {
        rel,
        scope,
        source,
        text,
    }
}

fn is_user(text: &str, file: &Path) -> bool {
    parse(file, text).doc_type.as_deref() == Some("user")
}

pub(super) fn memory_in(cx: &ApplyCx<'_>, req: &MemoryFile, access: &Access) -> Result<ApplyOut> {
    check_token(&req.idempotency_key, "idempotency_key")?;
    check_slug(&req.project, "project")?;
    check_memory_path(&req.dir, &req.name)?;
    let config = config(cx)?;
    let note = memory_note(&req.dir, &req.name, &req.project, &req.text);
    if !access.allows_write(note.scope, Some(&req.project)) {
        return Err(AclDeny.into());
    }

    let source = vault_source(config)?;
    let path = format!("{}/{}", source.name, note.rel);
    ensure_writable(config, &path)?;
    caught_up(cx, slice::from_ref(&path), || {
        land_memory(cx, req, access, &note, &path)
    })
}

fn land_memory(
    cx: &ApplyCx<'_>,
    req: &MemoryFile,
    access: &Access,
    note: &MemoryNote,
    path: &str,
) -> Result<ApplyOut> {
    let config = config(cx)?;
    let source = vault_source(config)?;
    let tx = cx.index.unchecked_transaction()?;
    if let Some(written) = cached(&tx, &req.idempotency_key, access, Grant::Write)? {
        return Ok(replay_out(written));
    }

    let mut redacted = redact::redact(&note.text);
    let marked = mark::stamp(&redacted.text, mark::MEMORY);
    let file = file_of(config, path)?;
    let existing = load_by_path(&tx, path)?;
    refuse_elsewhere(access, existing.as_ref(), &file)?;
    if let Some(row) = existing {
        let old = read_note(&file)?;
        // An import writes the note with no mark
        if old
            .as_ref()
            .is_some_and(|old| *old == marked || *old == redacted.text)
        {
            let mut written = written_from(&row, Db::Index, row.rev, Vec::new());
            written.status = "unchanged".into();
            store_key(&tx, &req.idempotency_key, "memory", &written)?;
            tx.commit()?;
            return Ok(replay_out(written));
        }

        let stale = req.rev.is_some_and(|rev| rev != row.rev)
            || match &old {
                None => false,
                Some(old) => !vouched(&tx, &row, old, note)? && !answered(&tx, &row, req.rev)?,
            };
        if stale {
            let why = match req.rev {
                Some(rev) => format!(
                    "The memory file {} changed. It last landed in [[{}]] at rev {rev}, and the note is at rev {}.",
                    note.source, row.path, row.rev
                ),
                None => format!(
                    "The memory file {} changed, and [[{}]] was written by someone else since it was imported.",
                    note.source, row.path
                ),
            };
            let parked = Parked {
                key: &req.idempotency_key,
                kind: "memory",
                agent: "claude",
                session: "memory",
                why,
                body: &redacted.text,
            };
            // The note can be wider than the memory file, which keeps its own scope
            let row = Row {
                scope: note.scope.into(),
                project: Some(req.project.clone()),
                ..row
            };
            return park(config, tx, Db::Index, &row, &parked);
        }
    }

    redacted.text = marked;
    commit_indexed(
        cx,
        (Db::Index, tx),
        source,
        path,
        &redacted,
        (&req.idempotency_key, "memory"),
    )
}

/// The note has the import's source and a text brain wrote. An imported note has no mark and no event,
/// and it is at rev 1 until something changes it
fn vouched(tx: &Transaction<'_>, row: &Row, old: &str, note: &MemoryNote) -> Result<bool> {
    Ok(
        doc_source(tx, row.id)?.as_deref() == Some(note.source.as_str())
            && (mark::is_own(tx, row, old, (mark::MEMORY, "memory"))?
                || (row.rev == 1 && !mark::has(old, mark::MEMORY))),
    )
}

/// Whether brain gave this client the rev of the note. A reindex starts the revs again and drops the
/// stored answers with them, so an answer that is still here is of this very text
fn answered(tx: &Transaction<'_>, row: &Row, rev: Option<i64>) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM idempotency
             WHERE kind = 'memory' AND json_extract(result, '$.path') = ?1
               AND json_extract(result, '$.rev') = ?2)",
        params![row.path, rev],
        |found| found.get(0),
    )?)
}

/// The encoded folder Claude names after a cwd, and a plain note name in it
fn check_memory_path(dir: &str, name: &str) -> Result<()> {
    let dir_ok = !dir.is_empty()
        && dir.len() <= 200
        && dir.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    let name_ok = name.len() > 3
        && name.len() <= 200
        && is_note_name(name)
        && !name.starts_with('.')
        && !name
            .chars()
            .any(|c| c.is_control() || c == '/' || c == '\\' || c == ':');
    if dir_ok && name_ok {
        Ok(())
    } else {
        Err(BadQuery("memory file path is invalid".into()).into())
    }
}

fn doc_source(tx: &Transaction<'_>, id: i64) -> Result<Option<String>> {
    Ok(
        tx.query_row("SELECT source FROM docs WHERE id = ?1", [id], |row| {
            row.get(0)
        })?,
    )
}

pub(super) fn forget_in(cx: &ApplyCx<'_>, req: &Forget, access: &Access) -> Result<ApplyOut> {
    check_token(&req.agent, "agent")?;
    check_token(&req.session, "session")?;
    check_token(&req.idempotency_key, "idempotency_key")?;
    check_token(&req.reason, "reason")?;
    let (db, doc_id_num) = parse_doc_id(&req.id)?;
    let config = config(cx)?;
    let tx = pick(cx, db).unchecked_transaction()?;
    if let Some(written) = cached(&tx, &req.idempotency_key, access, Grant::Write)? {
        return Ok(replay_out(written));
    }
    let row = load_row(&tx, doc_id_num)?.ok_or_else(|| DocMissing(req.id.clone()))?;
    ensure_writable(config, &row.path)?;
    if !access.allows_write(&row.scope, row.project.as_deref()) {
        return Err(AclDeny.into());
    }
    if row.always && !access.allows_admin(&row.scope, row.project.as_deref()) {
        return Err(WriteDeny("always-rule").into());
    }
    if row.rev != req.rev {
        return Err(Conflict { rev: row.rev }.into());
    }
    let file = file_of(config, &row.path)?;
    let old = read_note(&file)?.unwrap_or_default();
    let now = clock::now_utc();
    let source_ref = provenance(&req.agent, &req.session);
    let content = rewrite(
        &old,
        &[
            ("status", "superseded".into()),
            ("updated", now.clone()),
            ("agent", req.agent.clone()),
            ("source", source_ref.clone()),
        ],
        None,
    );
    let bytes = content.into_bytes();
    let hash = sha256_hex(&bytes);
    let rev = row.rev + 1;
    tx.execute(
        "UPDATE docs SET hash = ?1, rev = ?2, status = 'superseded', updated = ?3, agent = ?4, source = ?5
         WHERE id = ?6",
        params![hash, rev, now, req.agent, source_ref, row.id],
    )?;
    let written = Written {
        status: "superseded".into(),
        rev,
        ..written_from(&row, db, rev, Vec::new())
    };
    log_ledger(
        &tx,
        "forget",
        &row.path,
        &ledger_body(&written.id, &req.agent, &req.session, Some(&req.reason)),
    )?;
    store_key(&tx, &req.idempotency_key, "forget", &written)?;
    log_event(&tx, "forget", &serde_json::to_string(&written)?)?;
    commit_files(
        tx,
        None,
        &[Planned {
            path: file,
            bytes: Some(bytes),
        }],
    )?;
    Ok(ApplyOut {
        result: Ok(written),
        embeds: Vec::new(),
        changed: true,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;
    use std::{fs, thread};

    use crate::store::acl::Access;
    use crate::store::sqlite;
    use crate::upkeep::ingest::ingest;
    use crate::vault::write::files::file_of;
    use crate::vault::write::remember::remember;
    use crate::vault::write::tests::{Tree, edit_req, remember_req};
    use crate::vault::write::{Conflict, Edit, Forget, WriteDeny, edit, forget};

    #[test]
    fn two_edits_with_the_same_rev_conflict() {
        let tree = Tree::new();
        let access = Access::all();
        let written = remember(
            &tree.writer,
            &access,
            remember_req("race-note", "## Note\n\nold\n", "race-create"),
        )
        .unwrap();
        let w1 = tree.writer.clone();
        let w2 = tree.writer.clone();
        let (tx1, rx1) = mpsc::channel();
        let (tx2, rx2) = mpsc::channel();
        let id = written.id.clone();
        let rev = written.rev;
        thread::spawn(move || {
            let _ = tx1.send(edit(
                &w1,
                &Access::all(),
                edit_req(&id, rev, "Note", "left", "race-left"),
            ));
        });
        let id = written.id.clone();
        thread::spawn(move || {
            let _ = tx2.send(edit(
                &w2,
                &Access::all(),
                edit_req(&id, rev, "Note", "right", "race-right"),
            ));
        });
        let left = rx1.recv_timeout(Duration::from_secs(5)).expect("left");
        let right = rx2.recv_timeout(Duration::from_secs(5)).expect("right");
        let results = [left, right];
        let oks = results.iter().filter(|result| result.is_ok()).count();
        let conflicts = results
            .iter()
            .filter(|result| {
                result
                    .as_ref()
                    .err()
                    .is_some_and(|err| err.downcast_ref::<Conflict>().is_some())
            })
            .count();
        assert_eq!(oks, 1, "{results:?}");
        assert_eq!(conflicts, 1, "{results:?}");
        let file = fs::read_to_string(file_of(&tree.config, &written.path).unwrap()).unwrap();
        let changed = file.contains("left") || file.contains("right");
        assert!(changed, "{file}");
        assert!(!(file.contains("left") && file.contains("right")), "{file}");
    }

    #[test]
    fn a_spooled_edit_with_a_stale_rev_waits_in_the_inbox() {
        let tree = Tree::new();
        let access = Access::all();
        let note = remember(
            &tree.writer,
            &access,
            remember_req("parked", "## Note\n\nfirst\n", "park-create"),
        )
        .unwrap();
        let moved = edit(
            &tree.writer,
            &access,
            edit_req(&note.id, note.rev, "Note", "second", "park-moved"),
        )
        .unwrap();
        let target = file_of(&tree.config, &note.path).unwrap();
        let before = fs::read_to_string(&target).unwrap();

        let stale = Edit {
            spooled: true,
            ..edit_req(&note.id, note.rev, "Note", "late words", "park-late")
        };
        let parked = edit(&tree.writer, &access, stale.clone()).unwrap();
        assert_eq!(parked.status, "conflict");
        assert_eq!(parked.rev, moved.rev);
        let inbox = tree.config.vault.join(&parked.path);
        let text = fs::read_to_string(&inbox).unwrap();
        assert!(text.contains("late words"), "{text}");
        assert!(text.contains(&note.path), "{text}");
        assert!(text.contains("scope: project"), "{text}");
        assert_eq!(fs::read_to_string(&target).unwrap(), before);

        assert_eq!(edit(&tree.writer, &access, stale).unwrap(), parked);
        let notes = fs::read_dir(tree.config.vault.join("inbox"))
            .unwrap()
            .count();
        assert_eq!(notes, 1);

        // Without the spool flag the same stale rev is still a conflict
        let err = edit(
            &tree.writer,
            &access,
            edit_req(&note.id, note.rev, "Note", "late", "park-direct"),
        )
        .unwrap_err();
        assert!(err.downcast_ref::<Conflict>().is_some(), "{err:#}");
    }

    #[test]
    fn a_write_to_an_external_source_is_refused() {
        let tree = Tree::new();
        let note = tree
            .config
            .source("notes")
            .unwrap()
            .path
            .join("journal/hidden.md");
        fs::create_dir_all(note.parent().unwrap()).unwrap();
        let original = "---\ntitle: Hidden\n---\n\n## Note\n\nsecretword stays.\n";
        fs::write(&note, original).unwrap();
        ingest(&tree.config, &tree.writer).unwrap();
        let conn = sqlite::open_reader(&tree.config.personal_db()).unwrap();
        let (id, rev): (i64, i64) = conn
            .query_row(
                "SELECT id, rev FROM docs WHERE path = 'notes/journal/hidden.md'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let err = edit(
            &tree.writer,
            &Access::all(),
            edit_req(
                &format!("personal:{id}"),
                rev,
                "Note",
                "changed",
                "external-edit",
            ),
        )
        .unwrap_err();
        assert!(err.downcast_ref::<WriteDeny>().is_some(), "{err:#}");
        assert_eq!(
            err.downcast_ref::<WriteDeny>().unwrap().0,
            "read-only source"
        );
        assert_eq!(fs::read_to_string(&note).unwrap(), original);
        let err = forget(
            &tree.writer,
            &Access::all(),
            Forget {
                id: format!("personal:{id}"),
                rev,
                reason: "no".into(),
                agent: "claude".into(),
                session: "sess-1".into(),
                idempotency_key: "external-forget".into(),
            },
        )
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<WriteDeny>().unwrap().0,
            "read-only source"
        );
        assert_eq!(fs::read_to_string(&note).unwrap(), original);
        let mut same_name =
            remember_req("hidden", "should stay in the vault\n", "external-remember");
        same_name.scope = "personal".into();
        same_name.project = None;
        let written = remember(&tree.writer, &Access::all(), same_name).unwrap();
        assert!(written.path.starts_with("vault/"), "{written:?}");
        assert!(written.superseded.is_empty(), "{written:?}");
        assert_eq!(fs::read_to_string(&note).unwrap(), original);
    }
}
