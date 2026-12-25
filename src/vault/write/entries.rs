use std::{fs, slice};

use anyhow::{Context, Result};
use rusqlite::{Transaction, params};

use super::files::{
    NewRow, NoteText, body_of, caught_up, check_token, commit_files, commit_indexed, config,
    db_for, ensure_trailing_nl, ensure_writable, file_of, insert_doc, load_by_path, load_row,
    log_event, parse_doc_id, parse_scope, path_taken, pick, provenance, read_note,
    refuse_elsewhere, render_note, replace_body, rewrite, sha256_hex, vault_source, written_from,
};
use super::keys::{Grant, cached, replay_out, store_key};
use super::{AppendEntries, Approve, Planned, WriteDeny};
use crate::config::Config;
use crate::store::acl::{Access, AclDeny};
use crate::store::db::{ApplyCx, ApplyOut};
use crate::store::errors::{BadQuery, DocMissing, check_slug};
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
    refuse_elsewhere(access, existing.as_ref(), &file)?;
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
            && (scope != "project" || project == req.project.as_deref())
            && access.allows_write(scope, project);
        if !ours {
            return Err(AclDeny.into());
        }

        if row.always && !access.allows_admin(scope, project) {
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
    if db == Db::Index {
        remove_proposal(&tx, config, &written.id, &mut planned)?;
    }
    store_key(&tx, &key, "approve", &written)?;
    log_event(&tx, "approve", &serde_json::to_string(&written)?)?;
    commit_files(tx, None, &planned)?;
    if db != Db::Index {
        let _ = remove_proposal_later(cx, config, &written.id);
    }
    Ok(ApplyOut {
        result: Ok(written),
        embeds: Vec::new(),
        changed: true,
    })
}

/// The list of proposed rules, which the owner may also write in
fn proposal_path(config: &Config) -> Result<String> {
    Ok(format!(
        "{}/inbox/proposed-always.md",
        vault_source(config)?.name
    ))
}

pub(super) fn proposals_caught_up(
    cx: &ApplyCx<'_>,
    write: impl FnOnce() -> Result<ApplyOut>,
) -> Result<ApplyOut> {
    let path = proposal_path(config(cx)?)?;
    caught_up(cx, slice::from_ref(&path), write)
}

fn remove_proposal(
    tx: &Transaction<'_>,
    config: &Config,
    id: &str,
    planned: &mut Vec<Planned>,
) -> Result<()> {
    let path = proposal_path(config)?;
    let file = file_of(config, &path)?;
    let Some(old) = read_note(&file)? else {
        return Ok(());
    };
    let body = body_of(&old);
    let kept: String = body
        .split_inclusive('\n')
        .filter(|line| !line_has_id(line, id))
        .collect();
    let now = clock::now_utc();
    let bytes = rewrite(&old, &[("updated", now.clone())], Some(&kept)).into_bytes();
    if let Some(row) = load_by_path(tx, &path)? {
        tx.execute(
            "UPDATE docs SET hash = ?1, rev = ?2, updated = ?3 WHERE id = ?4",
            params![sha256_hex(&bytes), row.rev + 1, now, row.id],
        )?;
        // The personal connection is unused for links
        replace_body(tx, tx, Db::Index, row.id, &bytes)?;
    }
    planned.push(Planned {
        path: file,
        bytes: Some(bytes),
    });
    Ok(())
}

fn remove_proposal_later(cx: &ApplyCx<'_>, config: &Config, id: &str) -> Result<()> {
    let mut planned = Vec::new();
    let tx = cx.index.unchecked_transaction()?;
    remove_proposal(&tx, config, id, &mut planned)?;
    commit_files(tx, None, &planned)
}

pub(super) fn upsert_proposal(
    tx: &Transaction<'_>,
    cx: &ApplyCx<'_>,
    line: &str,
    planned: &mut Vec<Planned>,
) -> Result<i64> {
    let config = config(cx)?;
    let path = proposal_path(config)?;
    let file = file_of(config, &path)?;
    // The owner moved the list to a private scope
    if path_taken(cx.personal, &path)? {
        return Err(AclDeny.into());
    }

    let text = match read_note(&file)? {
        Some(old) => {
            let mut body = body_of(&old);
            if !body.lines().any(|existing| existing == line) {
                body = format!("{}{line}\n", ensure_trailing_nl(&body));
            }
            rewrite(&old, &[("updated", clock::now_utc())], Some(&body))
        }
        None => proposal_file(line),
    };
    let bytes = text.into_bytes();
    let hash = sha256_hex(&bytes);
    let now = clock::now_utc();
    let id = if let Some(row) = load_by_path(tx, &path)? {
        let rev = row.rev + 1;
        tx.execute(
            "UPDATE docs SET hash = ?1, rev = ?2, updated = ?3 WHERE id = ?4",
            params![hash, rev, now, row.id],
        )?;
        row.id
    } else {
        insert_doc(
            tx,
            &NewRow {
                path: &path,
                hash: &hash,
                rev: 1,
                title: "Proposed always-rules",
                doc_type: "reference",
                scope: "global",
                project: None,
                status: "active",
                created: Some(&now),
                updated: Some(&now),
                agent: Some("brain"),
                source: None,
                name: Some("proposed-always"),
                always: false,
            },
        )?
    };
    replace_body(tx, cx.personal, Db::Index, id, &bytes)?;
    planned.push(Planned {
        path: file,
        bytes: Some(bytes),
    });
    Ok(id)
}

fn line_has_id(line: &str, id: &str) -> bool {
    line.trim_end()
        .strip_prefix("- ")
        .is_some_and(|rest| rest == id || rest.starts_with(&format!("{id} ")))
}

fn proposal_file(line: &str) -> String {
    let body = format!("Proposed always-rules.\n{line}\n");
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
        created: None,
        updated: Some(&updated),
        body: &body,
    })
}
