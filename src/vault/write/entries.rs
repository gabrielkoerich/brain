use std::path::{Path, PathBuf};
use std::{fs, slice};

use anyhow::{Context, Result};
use rusqlite::{Transaction, params};

use super::edit::{Parked, conflict_note};
use super::files::{
    NoteText, body_of, caught_up, check_token, commit_files, commit_indexed, config, db_for,
    ensure_trailing_nl, ensure_writable, file_of, gate, load_by_path, load_row, log_event,
    log_redactions, other, parse_doc_id, parse_scope, pick, provenance, read_note, render_note,
    restore, rewrite, sha256_hex, vault_source, write_files, written_from,
};
use super::keys::{Grant, cached, replay_out, store_key};
use super::{AppendEntries, Approve, Planned, Remember, Row, WriteDeny};
use crate::config::{Config, Scope};
use crate::store::acl::{Access, AclDeny};
use crate::store::db::{ApplyCx, ApplyOut};
use crate::store::errors::{BadQuery, DocMissing, check_slug};
use crate::store::index::{index_paths, project_for, row_scope};
use crate::store::sqlite::Db;
use crate::text::entries::{
    Entry, MERGE_SIMILARITY, entry_id, parse_entries, render_entry, render_repeat, similarity,
    tokens,
};
use crate::text::frontmatter::split_and_parse;
use crate::{clock, text::redact};

pub(super) fn entries_in(
    cx: &ApplyCx<'_>,
    req: &AppendEntries,
    access: &Access,
) -> Result<ApplyOut> {
    check_token(&req.agent, "agent")?;
    check_token(&req.session, "session")?;
    check_token(&req.idempotency_key, "idempotency_key")?;
    check_slug(&req.topic, "topic")?;
    if let Some(project) = &req.project {
        check_slug(project, "project")?;
    }
    let scope = parse_scope(&req.scope)?;
    let rel = match (scope, req.project.as_deref()) {
        ("global", _) => format!("global/learnings/{}/entries.md", req.topic),
        ("project", Some(project)) => {
            format!("projects/{project}/learnings/{}/entries.md", req.topic)
        }
        ("personal", _) => format!("personal/learnings/{}/entries.md", req.topic),
        _ => return Err(BadQuery(format!("no learnings topic for scope {scope}")).into()),
    };
    if !access.allows_write(scope, req.project.as_deref()) {
        return Err(AclDeny.into());
    }
    let config = config(cx)?;
    let source = vault_source(config)?;
    let path = format!("{}/{rel}", source.name);
    ensure_writable(config, &path)?;
    caught_up(cx, slice::from_ref(&path), || {
        append_to(cx, req, access, scope, &path)
    })
}

fn append_to(
    cx: &ApplyCx<'_>,
    req: &AppendEntries,
    access: &Access,
    scope: &str,
    path: &str,
) -> Result<ApplyOut> {
    let config = config(cx)?;
    let db = db_for(scope);
    let tx = pick(cx, db).unchecked_transaction()?;
    if let Some(written) = cached(&tx, &req.idempotency_key, access, Grant::Write)? {
        return Ok(replay_out(written));
    }

    let now = clock::now_utc();
    let date = now.get(..10).unwrap_or(&now).to_string();
    let existing = load_by_path(&tx, path)?;
    let file = file_of(config, path)?;
    gate(access, existing.as_ref(), &file)?;
    let old = match &existing {
        Some(_) => {
            Some(fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?)
        }
        None => None,
    };
    let kept = split_and_parse(old.as_deref().unwrap_or_default()).0;
    if let Some(row) = &existing {
        let project = row.project.as_deref();
        // The row gives a file that names no scope the one of its folder, which the owner may not mean
        let ours = kept.scope.as_deref() == Some(scope)
            && row.scope == scope
            && (scope != "project" || project == req.project.as_deref());
        if !ours {
            return Err(AclDeny.into());
        }

        // The distiller appends with every grant, and an entry must not become part of a rule
        if row.always {
            return Err(WriteDeny("always-rule").into());
        }
    }

    let mut body = old
        .as_deref()
        .map_or_else(|| format!("# {} entries\n", req.topic), body_of);
    let mut known = parse_entries(&body);
    let self_id = existing.as_ref().map_or(-1, |row| row.id);
    let mut appended = 0;
    for cand in &req.candidates {
        let same = known
            .iter_mut()
            .filter(|entry| !entry.text.is_empty())
            .map(|entry| (similarity(&entry.text, &cand.text), entry))
            .filter(|(score, _)| *score >= MERGE_SIMILARITY)
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, entry)| entry);
        if let Some(entry) = same {
            let fresh: Vec<String> = cand
                .sessions
                .iter()
                .filter(|session| !entry.sessions.contains(session))
                .cloned()
                .collect();
            if fresh.is_empty() {
                continue;
            }
            let id = entry_id(&format!("{} {}", entry.id, fresh.join(",")));
            body = ensure_trailing_nl(&body);
            body.push_str(&render_repeat(&date, &id, &entry.id, &fresh));
            entry.sessions.extend(fresh);
            appended += 1;
            continue;
        }
        let id = entry_id(&cand.text);
        let related = related_names(&tx, &cand.text, self_id)?;
        body = ensure_trailing_nl(&body);
        body.push_str(&render_entry(
            &date,
            &id,
            &cand.text,
            &cand.sessions,
            &related,
        ));
        known.push(Entry {
            date: date.clone(),
            id,
            text: cand.text.clone(),
            sessions: cand.sessions.clone(),
        });
        appended += 1;
    }

    if appended == 0
        && let Some(row) = &existing
    {
        let written = written_from(row, db, row.rev, Vec::new());
        store_key(&tx, &req.idempotency_key, "entries", &written)?;
        tx.commit()?;
        return Ok(replay_out(written));
    }

    let owner = req.project.as_deref().unwrap_or(scope);
    let name = format!("{owner}-{}-entries", req.topic);
    let title = format!("{} entries", req.topic);
    let source_ref = provenance(&req.agent, &req.session);
    let content = match &old {
        Some(old) => {
            let mut sets = vec![
                ("type", "learning-entry".into()),
                ("status", "active".into()),
                ("updated", now.clone()),
                ("agent", req.agent.clone()),
                ("source", source_ref),
            ];
            // A file the owner started by hand can lack these, and one they set stays
            for (key, value) in [("name", name), ("title", title), ("created", now)] {
                if !kept.mapping.contains_key(key) {
                    sets.push((key, value));
                }
            }
            rewrite(old, &sets, Some(&body))
        }
        None => render_note(&NoteText {
            name: &name,
            title: &title,
            doc_type: "learning-entry",
            scope,
            project: req.project.as_deref(),
            status: "active",
            always: false,
            supersedes: &[],
            source: Some(&source_ref),
            agent: Some(&req.agent),
            created: Some(&now),
            updated: Some(&now),
            body: &body,
        }),
    };
    commit_indexed(
        cx,
        (db, tx),
        vault_source(config)?,
        path,
        &redact::redact(&content),
        (&req.idempotency_key, "entries"),
    )
}

/// Up to three named notes whose chunks hold at least half the learning's words
#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "token counts are far below 2^52, so they convert to f64 exactly"
)]
fn related_names(tx: &Transaction<'_>, text: &str, self_id: i64) -> Result<Vec<String>> {
    let wanted = tokens(text);
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let query = wanted
        .iter()
        .map(|token| format!("\"{token}\""))
        .collect::<Vec<_>>()
        .join(" OR ");
    let mut stmt = tx.prepare(
        "SELECT d.name, c.text FROM chunks_fts f
         JOIN chunks c ON c.id = f.rowid
         JOIN docs d ON d.id = c.doc_id
         WHERE chunks_fts MATCH ?1 AND d.name IS NOT NULL AND d.status = 'active'
           AND d.type NOT IN ('session', 'learning-entry', 'session-review') AND d.id != ?2
         ORDER BY bm25(chunks_fts) LIMIT 50",
    )?;
    let rows = stmt.query_map(params![query, self_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut best: Vec<(String, f64)> = Vec::new();
    for row in rows {
        let (name, chunk) = row?;
        let shared = wanted.intersection(&tokens(&chunk)).count();
        let score = shared as f64 / wanted.len() as f64;
        if score < 0.5 {
            continue;
        }
        match best.iter_mut().find(|(seen, _)| *seen == name) {
            Some(slot) => slot.1 = slot.1.max(score),
            None => best.push((name, score)),
        }
    }
    best.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok(best.into_iter().take(3).map(|(name, _)| name).collect())
}

pub(super) fn approve_in(cx: &ApplyCx<'_>, req: &Approve, access: &Access) -> Result<ApplyOut> {
    check_token(&req.agent, "agent")?;
    check_token(&req.session, "session")?;
    let key = if req.idempotency_key.is_empty() {
        format!("rule-approve:{}", req.id)
    } else {
        check_token(&req.idempotency_key, "idempotency_key")?;
        req.idempotency_key.clone()
    };
    let (db, doc_id_num) = parse_doc_id(&req.id)?;
    let config = config(cx)?;
    let tx = pick(cx, db).unchecked_transaction()?;
    if let Some(written) = cached(&tx, &key, access, Grant::Admin)? {
        return Ok(replay_out(written));
    }
    let row = load_row(&tx, doc_id_num)?.ok_or_else(|| DocMissing(req.id.clone()))?;
    ensure_writable(config, &row.path)?;
    if !access.allows_admin(&row.scope, row.project.as_deref()) {
        return Err(WriteDeny("always-rule").into());
    }
    let file = file_of(config, &row.path)?;
    let old = read_note(&file)?.unwrap_or_default();
    let now = clock::now_utc();
    let source_ref = provenance(&req.agent, &req.session);
    let content = rewrite(
        &old,
        &[
            ("always", "true".into()),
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
        "UPDATE docs SET hash = ?1, rev = ?2, updated = ?3, agent = ?4, source = ?5, always = 1 WHERE id = ?6",
        params![hash, rev, now, req.agent, source_ref, row.id],
    )?;
    let written = written_from(&row, db, rev, Vec::new());
    let mut planned = vec![Planned {
        path: file,
        bytes: Some(bytes),
    }];
    let listed = unlist(&tx, config, access, &written.id, &mut planned)?;
    store_key(&tx, &key, "approve", &written)?;
    log_event(&tx, "approve", &serde_json::to_string(&written)?)?;
    let embeds = if listed {
        commit_with_list(cx, (db, tx), &planned)?
    } else {
        commit_files(tx, &planned)?;
        Vec::new()
    };
    Ok(ApplyOut {
        result: Ok(written),
        embeds,
        changed: true,
    })
}

/// The proposal list, its path in the index and its file
fn proposal_list(config: &Config) -> Result<(String, PathBuf)> {
    let path = format!("{}/inbox/proposed-always.md", vault_source(config)?.name);
    let file = file_of(config, &path)?;
    Ok((path, file))
}

/**
 * The text of the proposal list for a caller that may change it, a new one when there is no
 * file. A write to the default list, global and of no project, needs only the grant on the
 * note it is about. A list the owner gave another place needs `write` there, or `admin` when it is
 * a rule. Nobody changes one whose place cannot be read, since the owner may mean a narrower one
 **/
fn open_list(config: &Config, access: &Access, file: &Path) -> Result<Option<String>> {
    let old = match read_note(file) {
        Ok(Some(old)) => old,
        Ok(None) => return Ok(Some(new_list())),
        Err(err) => {
            eprintln!("the proposal list is left as it is: {err:#}");
            return Ok(None);
        }
    };
    let fields = split_and_parse(&old).0;
    let named = fields.scope.as_deref();
    let unread = match named {
        Some(scope) => Scope::parse_name(scope).is_none(),
        None => fields.mapping.contains_key("scope"),
    };
    if fields.warning.is_some() || unread {
        return Ok(None);
    }

    let source = vault_source(config)?;
    let scope = row_scope(source, file, named);
    let project = project_for(source, &source.rel(file), fields.project);
    let project = project.as_deref();
    let may = if fields.always == Some(true) {
        access.allows_admin(scope.as_str(), project)
    } else {
        (scope == Scope::Global && project.is_none())
            || access.allows_write(scope.as_str(), project)
    };
    Ok(may.then_some(old))
}

/// Takes the line `propose` wrote for a note out of the list. True when that changes the list
fn unlist(
    tx: &Transaction<'_>,
    config: &Config,
    access: &Access,
    id: &str,
    planned: &mut Vec<Planned>,
) -> Result<bool> {
    let (path, file) = proposal_list(config)?;
    let Some(old) = open_list(config, access, &file)? else {
        return Ok(false);
    };
    let body = body_of(&old);
    let kept: String = body
        .split_inclusive('\n')
        .filter(|line| !is_line_of(line, id))
        .collect();
    if kept == body {
        return Ok(false);
    }

    let text = rewrite(&old, &[("updated", clock::now_utc())], Some(&kept));
    plan_list(tx, (&path, file), &text, planned)?;
    Ok(true)
}

/**
 * Adds the note `req` wrote to the list of proposed always-rules, under the text the list holds.
 * True when that changes the list. The line waits in a private inbox note instead when the caller
 * may not change the list. The list is wider than a private note, so it gets no name of one
 **/
pub(super) fn propose(
    tx: &Transaction<'_>,
    config: &Config,
    access: &Access,
    (id, req): (&str, &Remember),
    planned: &mut Vec<Planned>,
) -> Result<bool> {
    let line = if db_for(&req.scope) == Db::Personal {
        format!("- {id}\n")
    } else {
        format!("- {id} {}\n", req.name)
    };
    let (path, file) = proposal_list(config)?;
    let Some(old) = open_list(config, access, &file)? else {
        let row = Row {
            id: 0,
            path: path.clone(),
            rev: load_by_path(tx, &path)?.map_or(0, |row| row.rev),
            scope: "personal".into(),
            project: None,
            status: String::new(),
            created: None,
            always: false,
        };
        let parked = Parked {
            key: &format!("{}:proposal", req.idempotency_key),
            kind: "proposal",
            agent: &req.agent,
            session: &req.session,
            why: format!("A proposed always-rule could not go in [[{path}]]."),
            body: &line,
        };
        planned.push(conflict_note(config, &row, &parked).1);
        return Ok(false);
    };
    let text = rewrite(
        &old,
        &[("status", "active".into()), ("updated", clock::now_utc())],
        Some(&format!("{}{line}", ensure_trailing_nl(&body_of(&old)))),
    );
    plan_list(tx, (&path, file), &text, planned)?;
    Ok(true)
}

fn plan_list(
    tx: &Transaction<'_>,
    (path, file): (&str, PathBuf),
    text: &str,
    planned: &mut Vec<Planned>,
) -> Result<()> {
    let redacted = redact::redact(text);
    log_redactions(tx, path, &redacted)?;
    planned.push(Planned {
        path: file,
        bytes: Some(redacted.text.into_bytes()),
    });
    Ok(())
}

/// Commits a write that also changes the proposal list, which gets the row an ingest gives its file.
/// `tx` is open on `db`. Returns the docs of the list to embed
pub(super) fn commit_with_list(
    cx: &ApplyCx<'_>,
    (db, tx): (Db, Transaction<'_>),
    planned: &[Planned],
) -> Result<Vec<(Db, i64)>> {
    let config = config(cx)?;
    let file = proposal_list(config)?.1;
    let list = other(cx, db).unchecked_transaction()?;
    let (index, personal) = match db {
        Db::Index => (&tx, &list),
        Db::Personal => (&list, &tx),
    };
    let saved = write_files(planned)?;
    let embeds = match index_paths(index, personal, config, vault_source(config)?, &[file]) {
        Ok(embeds) => embeds,
        Err(err) => {
            restore(&saved);
            return Err(err);
        }
    };
    if let Err(err) = tx.commit() {
        restore(&saved);
        return Err(err.into());
    }
    // The note is committed and the list's file is written, so an ingest rebuilds a lost row
    list.commit()?;
    Ok(embeds)
}

/// The whole line is what `propose` writes, `- <id> <name>`. One with more words is the owner's
fn is_line_of(line: &str, id: &str) -> bool {
    let mut words = line.split_whitespace();
    words.next() == Some("-") && words.next() == Some(id) && words.nth(1).is_none()
}

fn new_list() -> String {
    let updated = clock::now_utc();
    render_note(&NoteText {
        name: "proposed-always",
        title: "Proposed always-rules",
        doc_type: "reference",
        scope: "global",
        project: None,
        status: "active",
        always: false,
        supersedes: &[],
        source: None,
        agent: Some("brain"),
        created: Some(&updated),
        updated: Some(&updated),
        body: "Proposed always-rules.\n",
    })
}
