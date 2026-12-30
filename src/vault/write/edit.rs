use std::fmt::Write as _;
use std::path::Path;
use std::{fs, slice};

use anyhow::{Context, Result};
use rusqlite::{Transaction, params};

use super::files::{
    body_of, caught_up, check_token, commit_files, commit_indexed, config, doc_id,
    ensure_trailing_nl, ensure_writable, file_of, gate, ledger_body, load_by_path, load_row,
    log_event, log_ledger, log_redactions, other, parse_doc_id, pick, provenance, put_section,
    read_note, replace_body, rewrite, sha256_hex, vault_source, written_from,
};
use super::keys::{Grant, cached, replay_out, store_key};
use super::{Conflict, Edit, Forget, MemoryFile, Planned, Row, WriteDeny, mark};
use crate::config::{Config, is_note_name};
use crate::store::acl::{Access, AclDeny};
use crate::store::db::{ApplyCx, ApplyOut, Written};
use crate::store::errors::{BadQuery, DocMissing, check_slug};
use crate::store::index::{file_day, title_of};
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
    let section = req
        .section
        .as_deref()
        .filter(|section| !section.trim().is_empty() && !req.force);
    let new_body = match section {
        Some(section) => put_section(&body, section, &req.body)?,
        None => ensure_trailing_nl(&req.body),
    };
    let now = clock::now_utc();
    let source_ref = provenance(&req.agent, &req.session);
    let fields = [
        ("updated", now.clone()),
        ("agent", req.agent.clone()),
        ("source", source_ref.clone()),
    ];
    let content = keep_day(&file, rewrite(&old, &fields, Some(&new_body)));
    let mut redacted = redact::redact(&content);
    redacted.text = mark::restamp(&old, redacted.text);
    let title = title_of(&file, &parse(&file, &redacted.text));
    let bytes = redacted.text.as_bytes().to_vec();
    let hash = sha256_hex(&bytes);
    let rev = row.rev + 1;
    tx.execute(
        "UPDATE docs SET hash = ?1, rev = ?2, updated = ?3, agent = ?4, source = ?5, title = ?6 WHERE id = ?7",
        params![hash, rev, now, req.agent, source_ref, title, row.id],
    )?;
    replace_body(&tx, other(cx, db), db, row.id, &bytes)?;
    let written = written_from(&row, db, rev, Vec::new());
    store_key(&tx, &req.idempotency_key, "edit", &written)?;
    log_redactions(&tx, &row.path, &redacted)?;
    log_event(&tx, "edit", &serde_json::to_string(&written)?)?;
    commit_files(
        tx,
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

/// A write makes the file anew, so a title that shows the file's day would move to today. The day goes
/// into `created`, unless the frontmatter is broken or holds some `created` already
fn keep_day(file: &Path, content: String) -> String {
    let note = parse(file, &content);
    let holds = frontmatter::split_raw(&content).is_some_and(|(yaml, _)| {
        let lines = yaml.lines().collect::<Vec<_>>();
        lines.iter().enumerate().any(|(at, line)| {
            let value = line
                .split_once(':')
                .filter(|(key, _)| key.trim().trim_matches(['"', '\'']) == "created")
                .map(|(_, value)| value);
            let below = || {
                lines[at + 1..]
                    .iter()
                    .find(|next| !next.trim().is_empty() && !next.trim_start().starts_with('#'))
                    .is_some_and(|next| next.starts_with([' ', '\t', '-']))
            };
            value.is_some_and(|value| {
                !line.starts_with("created:") || !value.trim().is_empty() || below()
            })
        })
    });
    if !note.undated || holds || !note.warnings.is_empty() {
        return content;
    }

    match file_day(file) {
        Some(day) => upsert_fields(&content, &[("created", &day)]),
        None => content,
    }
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
    commit_files(tx, &[note])?;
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

fn is_rule(text: &str, note: &MemoryNote) -> bool {
    parse(&note.rel, text).always == Some(true)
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
    let mut marked = mark::stamp(&redacted.text, mark::MEMORY);
    // Turned off for a caller that is no admin, so its save still lands
    if !access.allows_admin(note.scope, Some(&req.project)) && is_rule(&marked, note) {
        redacted.text = upsert_fields(&redacted.text, &[("always", "false")]);
        marked = mark::stamp(&redacted.text, mark::MEMORY);
        if is_rule(&marked, note) {
            return Err(WriteDeny("always-rule").into());
        }
    }
    let file = file_of(config, path)?;
    let existing = load_by_path(&tx, path)?;
    gate(access, existing.as_ref(), &file)?;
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
                Some(old) => !vouched(&tx, &row, old, note)?,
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
    let bytes = keep_day(&file, content).into_bytes();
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
    use std::fs::{self, File};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, UNIX_EPOCH};

    use crate::parse;
    use crate::store::acl::Access;
    use crate::store::index::title_of;
    use crate::store::sqlite;
    use crate::text::frontmatter;
    use crate::upkeep::ingest::ingest;
    use crate::vault::write::edit::keep_day;
    use crate::vault::write::files::file_of;
    use crate::vault::write::remember::remember;
    use crate::vault::write::tests::{Tree, edit_req, remember_req};
    use crate::vault::write::{Conflict, Edit, Forget, WriteDeny, edit, forget};

    #[test]
    fn an_edit_is_never_refused_for_its_section() {
        let tree = Tree::new();
        let access = Access::all();
        let note = remember(
            &tree.writer,
            &access,
            remember_req("plan", "old words", "k1"),
        )
        .unwrap();
        let read = || fs::read_to_string(file_of(&tree.config, &note.path).unwrap()).unwrap();
        let mut req = edit_req(&note.id, 1, "Steps", "drain it", "k2");
        assert_eq!(edit(&tree.writer, &access, req.clone()).unwrap().rev, 2);
        assert!(
            read().ends_with("old words\n\n## Steps\n\ndrain it\n"),
            "{}",
            read()
        );

        // A stale rev still conflicts, also for the whole body
        req.section = None;
        req.body = "# New\n\nwhole".into();
        req.idempotency_key = "k3".into();
        assert!(
            edit(&tree.writer, &access, req.clone())
                .unwrap_err()
                .is::<Conflict>()
        );
        req.rev = 2;
        req.idempotency_key = "k4".into();
        assert_eq!(edit(&tree.writer, &access, req).unwrap().rev, 3);
        assert_eq!(frontmatter::body(&read()).trim(), "# New\n\nwhole");
    }

    #[test]
    fn a_created_with_its_value_on_the_next_lines_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Untitled.md");
        fs::write(&file, "words\n").unwrap();
        for value in ["  when: later", "- later", "\n  # soon\n  when: later"] {
            for key in ["created", "created ", "\"created\"", "'created'"] {
                let note = format!("---\n{key}:\n{value}\ntags: a\n---\n\nwords\n");
                assert_eq!(keep_day(&file, note.clone()), note);
            }
        }
        let spaced = "---\ncreated :\ntags: a\n---\n\nwords\n";
        assert_eq!(keep_day(&file, spaced.into()), spaced);
        let empty = keep_day(&file, "---\ncreated:\ntags: a\n---\n\nwords\n".into());
        assert!(!empty.contains("created:\n"), "{empty}");
    }

    #[test]
    fn an_edit_of_a_note_nobody_named_moves_its_title() {
        let tree = Tree::new();
        let file = tree.config.vault.join("projects/shop/Untitled.md");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "---\ncreated: 2026-10-01\n---\n\nfirst words here\n").unwrap();
        ingest(&tree.config, &tree.writer).unwrap();
        let row = || {
            sqlite::open_reader(&tree.config.index_db())
                .unwrap()
                .query_row(
                    "SELECT id, title, rev FROM docs WHERE path LIKE '%Untitled.md'",
                    [],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    },
                )
                .unwrap()
        };
        let (id, title, rev) = row();
        assert_eq!(title, "2026-10-01 · first words here");
        let mut req = edit_req(&format!("index:{id}"), rev, "", "other words now", "k1");
        req.section = None;
        edit(&tree.writer, &Access::all(), req).unwrap();
        assert_eq!(row().1, "2026-10-01 · other words now");

        // With no day in the note the file's own is kept, which the write would move to today
        fs::write(&file, "loose words here\n").unwrap();
        let old = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        ingest(&tree.config, &tree.writer).unwrap();
        let (id, title, rev) = row();
        assert_eq!(title, "2020-09-13 · loose words here");
        let mut req = edit_req(&format!("index:{id}"), rev, "", "tight words here", "k2");
        req.section = None;
        edit(&tree.writer, &Access::all(), req).unwrap();
        assert_eq!(row().1, "2020-09-13 · tight words here");
        let text = fs::read_to_string(&file).unwrap();
        assert_eq!(title_of(&file, &parse(&file, &text)), row().1);

        // Also when the edit takes the heading away, and when the note is retired
        for (at, retire) in [false, true].into_iter().enumerate() {
            fs::write(&file, "# Named\n\nwords\n").unwrap();
            if retire {
                fs::write(&file, "words\n").unwrap();
            }
            File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(old)
                .unwrap();
            ingest(&tree.config, &tree.writer).unwrap();
            let (id, _, rev) = row();
            let id = format!("index:{id}");
            if retire {
                let req = Forget {
                    id,
                    rev,
                    reason: "old".into(),
                    agent: "claude".into(),
                    session: "sess-1".into(),
                    idempotency_key: "f1".into(),
                };
                forget(&tree.writer, &Access::all(), req).unwrap();
            } else {
                let mut req = edit_req(&id, rev, "", "plain words", &format!("e{at}"));
                req.section = None;
                edit(&tree.writer, &Access::all(), req).unwrap();
            }
            let text = fs::read_to_string(&file).unwrap();
            assert!(row().1.starts_with("2020-09-13"), "{}", row().1);
            assert_eq!(title_of(&file, &parse(&file, &text)), row().1);
        }
        // An empty one from a template is filled, and the word elsewhere is no `created`
        fs::write(
            &file,
            "---\ncreated:\nsummary: recreated later\n---\n\nwords\n",
        )
        .unwrap();
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        ingest(&tree.config, &tree.writer).unwrap();
        let (id, _, rev) = row();
        let mut req = edit_req(&format!("index:{id}"), rev, "", "plain words", "e8");
        req.section = None;
        edit(&tree.writer, &Access::all(), req).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert_eq!(text.matches("created: ").count(), 1, "{text}");
        assert!(text.contains("2020-09-13"), "{text}");

        // A `created` of another shape is the owner's, and stays
        fs::write(&file, "---\nmeta:\n  created: long ago\n---\n\nwords\n").unwrap();
        ingest(&tree.config, &tree.writer).unwrap();
        let (id, _, rev) = row();
        let mut req = edit_req(&format!("index:{id}"), rev, "", "plain words", "e9");
        req.section = None;
        edit(&tree.writer, &Access::all(), req).unwrap();
        assert!(
            fs::read_to_string(&file)
                .unwrap()
                .contains("meta:\n  created: long ago\n")
        );
    }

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
