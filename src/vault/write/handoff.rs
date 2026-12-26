use std::fmt::Write as _;
use std::slice;

use anyhow::Result;
use rusqlite::{Transaction, params};

use super::edit::{Parked, conflict_note};
use super::files::{
    NewRow, NoteText, caught_up, check_token, commit_files, config, doc_id, ensure_trailing_nl,
    ensure_writable, file_of, gate, insert_doc, load_by_path, log_event, log_redactions,
    names_scope, provenance, read_note, render_note, replace_body, sha256_hex, vault_source,
    written_from,
};
use super::keys::{Grant, cached, replay_out, store_key};
use super::{Handoff, HandoffBy, Planned, Row, WriteDeny, mark};
use crate::clock::stamp_secs;
use crate::config::Config;
use crate::store::acl::{Access, AclDeny};
use crate::store::db::{ApplyCx, ApplyOut, Written};
use crate::store::errors::{BadQuery, check_slug};
use crate::store::sqlite::Db;
use crate::text::frontmatter::split_raw;
use crate::{clock, text::redact};

pub(super) fn handoff_in(
    cx: &ApplyCx<'_>,
    req: &Handoff,
    access: &Access,
    by: &HandoffBy,
) -> Result<ApplyOut> {
    check_token(&req.agent, "agent")?;
    check_token(&req.session, "session")?;
    check_token(&req.idempotency_key, "idempotency_key")?;
    check_slug(&req.project, "project")?;
    if req.body.trim().is_empty() {
        return Err(BadQuery("body is empty".into()).into());
    }
    if !access.allows_write("project", Some(&req.project)) {
        return Err(AclDeny.into());
    }
    let config = config(cx)?;
    let source = vault_source(config)?;
    let path = format!("{}/projects/{}/handoff.md", source.name, req.project);
    ensure_writable(config, &path)?;
    caught_up(cx, slice::from_ref(&path), || {
        replace_handoff(cx, req, access, by, &path)
    })
}

fn replace_handoff(
    cx: &ApplyCx<'_>,
    req: &Handoff,
    access: &Access,
    by: &HandoffBy,
    path: &str,
) -> Result<ApplyOut> {
    let config = config(cx)?;
    let tx = cx.index.unchecked_transaction()?;
    if let Some(written) = cached(&tx, &req.idempotency_key, access, Grant::Write)? {
        return Ok(replay_out(written));
    }
    // A handoff from a summary is dated by the summary, since it is true up to that time
    let (now, source_ref) = match by {
        HandoffBy::Summary { at, source } => (clock::format_utc(*at), source.clone()),
        HandoffBy::Agent | HandoffBy::Distiller { .. } => {
            (clock::now_utc(), provenance(&req.agent, &req.session))
        }
    };
    let existing = load_by_path(&tx, path)?;
    let file = file_of(config, path)?;
    match gate(access, existing.as_ref(), &file) {
        // An automatic handoff answers that it kept the owner's rule, which its caller may write in
        Err(err) if err.is::<WriteDeny>() && !matches!(by, HandoffBy::Agent) => {}
        done => done?,
    }
    let kept = match (by, &existing) {
        // An automatic handoff can have every grant, and the gate lets that past the owner's rule
        (HandoffBy::Distiller { .. } | HandoffBy::Summary { .. }, Some(row)) if row.always => true,
        (HandoffBy::Distiller { started }, Some(row)) => {
            agent_handoff_wins(&tx, row.id, &req.agent, &req.session, started.as_deref())?
        }
        (HandoffBy::Summary { at, .. }, Some(row)) => !summary_wins(&tx, row, *at)?,
        _ => false,
    };
    if let (true, Some(row)) = (kept, &existing) {
        let mut kept = written_from(row, Db::Index, row.rev, Vec::new());
        kept.status = "kept".into();
        return Ok(ApplyOut {
            result: Ok(kept),
            embeds: Vec::new(),
            changed: false,
        });
    }
    if let (HandoffBy::Summary { at, .. }, None) = (by, &existing)
        && !after_removal(&tx, path, *at)?
    {
        return Ok(nothing_written());
    }

    // Checked before the row and the events change, since both tell who wrote an unmarked note
    let mut by_hand = None;
    if let Some(row) = &existing
        && let Some(old) = read_note(&file)?
        && !mark::is_own(&tx, row, &old, (mark::HANDOFF, "handoff"))?
    {
        by_hand = Some(old);
    }

    // Decay ages a note from its creation too, so a late summary is created when it is written
    let created = existing
        .as_ref()
        .and_then(|row| row.created.clone())
        .unwrap_or_else(clock::now_utc);
    let rev = existing.as_ref().map_or(1, |row| row.rev + 1);
    let content = render_note(&NoteText {
        name: "handoff",
        title: "Handoff",
        doc_type: "handoff",
        scope: "project",
        project: Some(&req.project),
        status: "active",
        always: false,
        supersedes: &[],
        source: Some(&source_ref),
        agent: Some(&req.agent),
        created: Some(&created),
        updated: Some(&now),
        body: &req.body,
    });
    let mut redacted = redact::redact(&content);
    // The mark is of the text the file holds, so it comes after the redaction
    redacted.text = mark::stamp(&redacted.text, mark::HANDOFF);
    let bytes = redacted.text.as_bytes().to_vec();
    let hash = sha256_hex(&bytes);
    let id = if let Some(row) = &existing {
        tx.execute(
            "UPDATE docs SET hash = ?1, rev = ?2, title = 'Handoff', type = 'handoff', scope = 'project',
             project = ?3, status = 'active', updated = ?4, agent = ?5, source = ?6, name = 'handoff', always = 0
             WHERE id = ?7",
            params![hash, rev, req.project, now, req.agent, source_ref, row.id],
        )?;
        replace_body(&tx, cx.personal, Db::Index, row.id, &bytes)?;
        row.id
    } else {
        let id = insert_doc(
            &tx,
            &NewRow {
                path,
                hash: &hash,
                rev,
                title: "Handoff",
                doc_type: "handoff",
                scope: "project",
                project: Some(&req.project),
                status: "active",
                created: Some(&created),
                updated: Some(&now),
                agent: Some(&req.agent),
                source: Some(&source_ref),
                name: Some("handoff"),
                always: false,
            },
        )?;
        replace_body(&tx, cx.personal, Db::Index, id, &bytes)?;
        id
    };
    let written = Written {
        id: doc_id(Db::Index, id),
        path: path.to_string(),
        rev,
        status: "active".into(),
        scope: "project".into(),
        project: Some(req.project.clone()),
        superseded: Vec::new(),
    };
    store_key(&tx, &req.idempotency_key, "handoff", &written)?;
    log_redactions(&tx, &written.path, &redacted)?;
    log_event(&tx, "handoff", &serde_json::to_string(&written)?)?;
    let mut planned = Vec::new();
    if let (Some(row), Some(old)) = (&existing, &by_hand) {
        let (path, copy) = kept_copy(config, row, req, old);
        let payload = serde_json::json!({ "path": path, "target": row.path });
        log_event(&tx, "conflict", &payload.to_string())?;
        planned.push(copy);
    }
    planned.push(Planned {
        path: file,
        bytes: Some(bytes),
    });
    commit_files(tx, None, &planned)?;
    Ok(ApplyOut {
        result: Ok(written),
        embeds: vec![(Db::Index, id)],
        changed: true,
    })
}

/// The inbox note that keeps a handoff brain did not write, which `req` replaces. Its name holds the hash of
/// the old text, so a retry writes the same note and another edit never replaces it
fn kept_copy(config: &Config, row: &Row, req: &Handoff, old: &str) -> (String, Planned) {
    let (yaml, body) = split_raw(old).unwrap_or(("", old));
    let mut text = ensure_trailing_nl(body);
    if !yaml.is_empty() {
        let _ = write!(
            text,
            "\nIts frontmatter was:\n\n```yaml\n{}```\n",
            ensure_trailing_nl(yaml)
        );
    }
    let mut row = row.clone();
    if !names_scope(old) {
        row.scope = "personal".into();
        row.project = None;
    }
    conflict_note(
        config,
        &row,
        &Parked {
            key: &format!("{}:{}", req.idempotency_key, sha256_hex(old.as_bytes())),
            kind: "handoff",
            agent: &req.agent,
            session: &req.session,
            why: format!(
                "[[{}]] held a text brain did not write, such as an edit by hand, when a new handoff replaced it. This is that text.",
                row.path
            ),
            body: &text,
        },
    )
}

/// An agent wrote this handoff in the session, or after it started. An MCP call often names no
/// session, so the time is the check that catches those
fn agent_handoff_wins(
    tx: &Transaction<'_>,
    id: i64,
    distiller: &str,
    session: &str,
    started: Option<&str>,
) -> Result<bool> {
    let (agent, source, updated): (Option<String>, Option<String>, Option<String>) = tx.query_row(
        "SELECT agent, source, updated FROM docs WHERE id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if agent.as_deref().is_none_or(|agent| agent == distiller) {
        return Ok(false);
    }

    let same = source.is_some_and(|source| source.ends_with(&format!(":session/{session}")));
    let since =
        matches!((updated, started), (Some(updated), Some(started)) if updated.as_str() >= started);
    Ok(same || since)
}

/**
 * A handoff from a summary replaces an active or stale handoff whose `updated` is in an earlier
 * minute than the summary. One written from a summary carries the summary time as its `updated`, so
 * the same summary never writes twice, and a hand edit that moved `updated` is weighed by the edit.
 * A forgotten or archived handoff, or one with no `updated`, stays
 **/
fn summary_wins(tx: &Transaction<'_>, row: &Row, at: u64) -> Result<bool> {
    if !matches!(row.status.as_str(), "active" | "stale") {
        return Ok(false);
    }

    let updated: Option<String> =
        tx.query_row("SELECT updated FROM docs WHERE id = ?1", [row.id], |row| {
            row.get(0)
        })?;
    Ok(updated
        .as_deref()
        .and_then(stamp_secs)
        .is_some_and(|as_of| at / 60 > as_of / 60))
}

/// With no handoff row, a summary writes only when it is newer than the owner's last forget or prune of the note
fn after_removal(tx: &Transaction<'_>, path: &str, at: u64) -> Result<bool> {
    let removed: Option<String> = tx.query_row(
        "SELECT max(ts) FROM ledger WHERE path = ?1 AND kind IN ('forget', 'prune')",
        [path],
        |row| row.get(0),
    )?;
    Ok(removed
        .as_deref()
        .and_then(stamp_secs)
        .is_none_or(|removed| at > removed))
}

/// Nothing to write: the doc is no Claude session of a project, or it holds no summary that may win
pub(crate) fn nothing_written() -> ApplyOut {
    ApplyOut {
        result: Ok(Written {
            id: String::new(),
            path: String::new(),
            rev: 0,
            status: "none".into(),
            scope: String::new(),
            project: None,
            superseded: Vec::new(),
        }),
        embeds: Vec::new(),
        changed: false,
    }
}

/// The project's handoff from a compaction summary of the session `source`, true up to `at` in seconds since the epoch.
/// The watcher does not know who pushed the session, so this has the access every pusher of it has
pub(crate) fn summary_handoff(
    cx: &ApplyCx<'_>,
    req: &Handoff,
    at: u64,
    source: String,
) -> Result<ApplyOut> {
    let access = Access::project(&req.project);
    handoff_in(cx, req, &access, &HandoffBy::Summary { at, source })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::store::acl::Access;
    use crate::vault::write::files::file_of;
    use crate::vault::write::remember::remember;
    use crate::vault::write::tests::{Tree, edit_req, remember_req};
    use crate::vault::write::{Edit, Forget, Handoff, edit, forget, handoff};
    use crate::{read::context, store::sqlite};

    #[test]
    fn session_activity_tells_a_handoff_from_other_writes() {
        let tree = Tree::new();
        let access = Access::all();
        let activity = |session: &str| {
            context::session_activity(&tree.config, "shop", session, &access).unwrap()
        };
        assert!(!activity("sess-1").changed && !activity("sess-1").handoff);

        remember(
            &tree.writer,
            &access,
            remember_req("note-1", "a fact\n", "key-1"),
        )
        .unwrap();
        let seen = activity("sess-1");
        assert!(seen.changed && !seen.handoff);
        assert!(!activity("sess-2").changed);

        handoff(
            &tree.writer,
            &access,
            Handoff {
                project: "shop".into(),
                body: "state\n".into(),
                agent: "claude".into(),
                session: "sess-1".into(),
                idempotency_key: "hand-1".into(),
            },
        )
        .unwrap();
        assert!(activity("sess-1").handoff);
        assert!(!activity("sess-2").handoff);
    }

    #[test]
    fn handoff_overwrites_one_note_and_edit_can_force_the_body() {
        let tree = Tree::new();
        let access = Access::all();
        let first = handoff(
            &tree.writer,
            &access,
            Handoff {
                project: "shop".into(),
                body: "first shift\n".into(),
                agent: "claude".into(),
                session: "sess-1".into(),
                idempotency_key: "hand-1".into(),
            },
        )
        .unwrap();
        let second = handoff(
            &tree.writer,
            &access,
            Handoff {
                project: "shop".into(),
                body: "second shift\n".into(),
                agent: "codex".into(),
                session: "sess-2".into(),
                idempotency_key: "hand-2".into(),
            },
        )
        .unwrap();
        assert_eq!(second.rev, 2);
        assert_eq!(first.path, second.path);
        let file = fs::read_to_string(file_of(&tree.config, &second.path).unwrap()).unwrap();
        assert!(file.contains("second shift"), "{file}");
        assert!(!file.contains("first shift"), "{file}");
        let replay = handoff(
            &tree.writer,
            &access,
            Handoff {
                project: "shop".into(),
                body: "third shift\n".into(),
                agent: "codex".into(),
                session: "sess-2".into(),
                idempotency_key: "hand-2".into(),
            },
        )
        .unwrap();
        assert_eq!(replay, second);

        let note = remember(
            &tree.writer,
            &access,
            remember_req("sections", "## Keep\n\nstay\n\n## Change\n\nold\n", "sec-1"),
        )
        .unwrap();
        let edited = edit(
            &tree.writer,
            &access,
            edit_req(&note.id, note.rev, "Change", "fresh", "sec-2"),
        )
        .unwrap();
        assert_eq!(edited.rev, note.rev + 1);
        let file = fs::read_to_string(file_of(&tree.config, &note.path).unwrap()).unwrap();
        assert!(file.contains("stay"), "{file}");
        assert!(file.contains("fresh"), "{file}");
        assert!(!file.contains("old"), "{file}");
        let forced = edit(
            &tree.writer,
            &access,
            Edit {
                force: true,
                section: None,
                body: "whole new body\n".into(),
                idempotency_key: "sec-3".into(),
                rev: edited.rev,
                ..edit_req(&note.id, edited.rev, "", "ignored", "sec-3")
            },
        )
        .unwrap();
        let file = fs::read_to_string(file_of(&tree.config, &forced.path).unwrap()).unwrap();
        assert!(file.contains("whole new body"), "{file}");
        assert!(!file.contains("stay"), "{file}");

        let forgotten = forget(
            &tree.writer,
            &access,
            Forget {
                id: note.id,
                rev: forced.rev,
                reason: "replaced".into(),
                agent: "claude".into(),
                session: "sess-1".into(),
                idempotency_key: "sec-4".into(),
            },
        )
        .unwrap();
        assert_eq!(forgotten.status, "superseded");
        let file = fs::read_to_string(file_of(&tree.config, &forgotten.path).unwrap()).unwrap();
        assert!(file.contains("status: superseded"), "{file}");
        let conn = sqlite::open_reader(&tree.config.index_db()).unwrap();
        let payload: String = conn
            .query_row(
                "SELECT payload FROM ledger WHERE kind = 'forget' AND path = ?1",
                [&forgotten.path],
                |row| row.get(0),
            )
            .unwrap();
        assert!(payload.contains("replaced"), "{payload}");
        assert!(payload.contains("claude"), "{payload}");
        assert!(payload.contains("sess-1"), "{payload}");
    }
}
