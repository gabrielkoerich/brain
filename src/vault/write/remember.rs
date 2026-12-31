use std::path::Path;
use std::result;

use anyhow::{Result, bail};
use rusqlite::{Transaction, params};

use super::entries::{commit_with_list, propose};
use super::files::{
    NewRow, NoteText, ahead, archive_row, body_of, caught_up, check_token, commit_files, config,
    db_for, doc_id, ensure_writable, file_of, insert_doc, ledger_body, log_event, log_ledger,
    log_redactions, note_rel, other, parse_scope, path_taken, pick, provenance,
    push_archive_and_delete, read_note, render_note, replace_body, sha256_hex, vacant_path,
    vault_source,
};
use super::keys::{Grant, cached, replay_out, store_key};
use super::{Active, AppendEntries, Planned, Remember, WriteDeny, append_entries, finish};
use crate::store::acl::{Access, AclDeny};
use crate::store::db::{Apply, ApplyCx, ApplyOut, Writer, Written};
use crate::store::errors::{BadQuery, check_slug};
use crate::store::index::title_of;
use crate::text::entries::{Candidate, MERGE_SIMILARITY, similarity};
use crate::text::frontmatter::split_and_parse;
use crate::text::marks::REVIEW_TYPE;
use crate::{
    clock, parse,
    text::{redact, title},
};

struct RememberJob {
    req: Remember,
    access: Access,
    fail_before_commit: bool,
}

/// Any name becomes a file name. One that lost a character ends in a hash of what was asked, and one
/// made from the text in the hash of the text, so neither supersedes a note with another name. Secrets
/// go first, since a cut or lowered one is not found
fn named(mut req: Remember) -> Remember {
    let raw = req.name.trim().to_string();
    let asked = redact::redact(&raw).text;
    if asked == req.name && check_slug(&asked, "name").is_ok() {
        return req;
    }

    let body = redact::redact(&req.body).text;
    let title = req
        .title
        .take()
        .map(|title| redact::redact(&title).text)
        .filter(|title| !title.trim().is_empty())
        .or_else(|| (!asked.is_empty()).then(|| asked.clone()))
        .unwrap_or_else(|| title::dated(&clock::today_date(), &title::first_words(&body)));
    let source = if asked.is_empty() { &title } else { &asked };
    let mut name = file_slug(source);
    let whole = asked == raw
        && raw.len() <= SLUG_MAX
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " -_".contains(c));
    if asked.is_empty() || name.is_empty() || !whole {
        // Even a short hash of a secret lets a guess of it be checked, so the text tells such names apart
        let seed = if asked.is_empty() {
            body
        } else if asked == raw {
            asked.clone()
        } else {
            format!("{asked}\n{body}")
        };
        let hash = sha256_hex(seed.as_bytes());
        if !name.is_empty() {
            name.push('-');
        }
        name.push_str(&hash[..8]);
    }
    req.name = name;
    req.title = Some(title);
    req
}

const SLUG_MAX: usize = 80;

fn file_slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= 80 {
            break;
        }
    }
    out.trim_matches(['-', '_']).to_string()
}

pub fn remember(writer: &Writer, access: &Access, req: Remember) -> Result<Written> {
    let req = named(req);
    if let Some(topic) = &req.topic {
        if req.doc_type.as_deref() != Some("learning") {
            return Err(BadQuery("topic needs type learning".into()).into());
        }

        if req.propose_always {
            return Err(BadQuery("topic cannot be combined with propose_always".into()).into());
        }

        if req.body.trim().is_empty() {
            return Err(BadQuery("body is empty".into()).into());
        }

        return append_entries(
            writer,
            access,
            AppendEntries {
                candidates: vec![Candidate {
                    scope: req.scope.clone(),
                    project: req.project.clone(),
                    topic: topic.clone(),
                    text: req.body.trim().to_string(),
                    sessions: vec![req.session.clone()],
                }],
                scope: req.scope,
                project: req.project,
                topic: topic.clone(),
                agent: req.agent,
                session: req.session,
                idempotency_key: req.idempotency_key,
            },
        );
    }

    writer.apply(Box::new(RememberJob {
        req,
        access: access.clone(),
        fail_before_commit: false,
    }))
}

impl Apply for RememberJob {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        finish(remember_in(cx, &self))
    }
}

fn remember_in(cx: &ApplyCx<'_>, job: &RememberJob) -> Result<ApplyOut> {
    let req = &job.req;
    let config = config(cx)?;
    check_token(&req.agent, "agent")?;
    check_token(&req.session, "session")?;
    check_token(&req.idempotency_key, "idempotency_key")?;
    check_slug(&req.name, "name")?;
    if let Some(project) = &req.project {
        check_slug(project, "project")?;
    }
    let scope = parse_scope(&req.scope)?;
    if scope == "project" && req.project.is_none() {
        return Err(BadQuery("project is missing".into()).into());
    }
    if req.body.trim().is_empty() {
        return Err(BadQuery("body is empty".into()).into());
    }
    if !job.access.allows_write(scope, req.project.as_deref()) {
        return Err(AclDeny.into());
    }
    let wants_always = req.always && !req.propose_always;
    if wants_always && !job.access.allows_admin(scope, req.project.as_deref()) {
        return Err(WriteDeny("always-rule").into());
    }

    if req.doc_type.as_deref() == Some(REVIEW_TYPE) {
        return Err(BadQuery("type session-review is for session_review".into()).into());
    }

    let db = db_for(scope);
    let source = vault_source(config)?;
    let rel = note_rel(scope, req.project.as_deref(), &req.name)?;
    let canonical = format!("{}/{}", source.name, rel);
    ensure_writable(config, &canonical)?;
    let conn = pick(cx, db);
    let tx = conn.unchecked_transaction()?;
    if let Some(written) = cached(&tx, &req.idempotency_key, &job.access, Grant::Write)? {
        return Ok(replay_out(written));
    }

    let now = clock::now_utc();
    let source_ref = provenance(&req.agent, &req.session);
    let doc_type = req
        .doc_type
        .clone()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "reference".into());
    let mut matches = find_active(&tx, &req.name, scope, req.project.as_deref())?;
    for row in find_similar(&tx, &req.body, scope, req.project.as_deref(), &doc_type)? {
        if !matches.iter().any(|seen| seen.id == row.id) {
            matches.push(row);
        }
    }
    // A read-only note can share the name and still must not be rewritten
    let matches: Vec<_> = matches
        .into_iter()
        .filter(|row| ensure_writable(config, &row.path).is_ok())
        .collect();
    let changed: Vec<String> = matches.iter().map(|row| row.path.clone()).collect();
    for path in &changed {
        if ahead(cx, config, path)? {
            // A hand edit can make a match an always-rule or another note, so match again on what the files say
            drop(tx);
            return caught_up(cx, &changed, || remember_in(cx, job));
        }
    }

    let blocked = matches.iter().any(|row| row.always);
    let proposed = req.propose_always || blocked;
    let mut planned = Vec::new();
    let mut superseded = Vec::new();
    let mut supersede_names = Vec::new();
    let leaves = !blocked && matches.iter().any(|row| row.path == canonical);
    let own = (scope, source_ref.as_str(), req.body.as_str());
    let held = !leaves
        && (path_taken(other(cx, db), &canonical)?
            || holds_other_note(&file_of(config, &canonical)?, own)?);
    let path = if !matches.is_empty() && !blocked {
        for row in &matches {
            let archived = archive_row(&tx, config, row, &now)?;
            push_archive_and_delete(&mut planned, config, &row.path, archived)?;
            superseded.push(doc_id(db, row.id));
            supersede_names.push(row.name.clone());
            log_ledger(
                &tx,
                "supersede",
                &row.path,
                &ledger_body(&doc_id(db, row.id), &req.agent, &req.session, None),
            )?;
        }
        // A note superseded by similarity keeps its own name, so the new path may still be taken
        if held || path_taken(&tx, &canonical)? {
            vacant_path((&tx, other(cx, db)), config, &canonical)?
        } else {
            canonical
        }
    } else if held || path_taken(&tx, &canonical)? {
        vacant_path((&tx, other(cx, db)), config, &canonical)?
    } else {
        canonical
    };

    let title = redact::redact(req.title.as_deref().unwrap_or(&req.name)).text;
    let stored_always = wants_always && !proposed;
    let content = render_note(&NoteText {
        name: &req.name,
        title: &title,
        doc_type: &doc_type,
        scope,
        project: req.project.as_deref(),
        status: "active",
        always: stored_always,
        supersedes: &supersede_names,
        source: Some(&source_ref),
        agent: Some(&req.agent),
        created: Some(&now),
        updated: Some(&now),
        body: &req.body,
    });
    let redacted = redact::redact(&content);
    let bytes = redacted.text.as_bytes().to_vec();
    let hash = sha256_hex(&bytes);
    let file = file_of(config, &path)?;
    let title = title_of(&file, &parse(&file, &redacted.text));
    let id = insert_doc(
        &tx,
        &NewRow {
            path: &path,
            hash: &hash,
            rev: 1,
            title: &title,
            doc_type: &doc_type,
            scope,
            project: req.project.as_deref(),
            status: "active",
            created: Some(&now),
            updated: Some(&now),
            agent: Some(&req.agent),
            source: Some(&source_ref),
            name: Some(&req.name),
            always: stored_always,
        },
    )?;
    replace_body(&tx, other(cx, db), db, id, &bytes)?;
    let written = Written {
        id: doc_id(db, id),
        path: path.clone(),
        rev: 1,
        status: "active".into(),
        scope: scope.to_string(),
        project: req.project.clone(),
        superseded,
    };
    let mut embeds = vec![(db, id)];
    planned.push(Planned {
        path: file,
        bytes: Some(bytes),
    });
    let listed = proposed && propose(&tx, config, &job.access, (&written.id, req), &mut planned)?;
    store_key(&tx, &req.idempotency_key, "remember", &written)?;
    log_redactions(&tx, &path, &redacted)?;
    log_event(&tx, "remember", &serde_json::to_string(&written)?)?;
    if job.fail_before_commit {
        bail!("forced failure before commit");
    }
    if listed {
        embeds.extend(commit_with_list(cx, (db, tx), &planned)?);
    } else {
        commit_files(tx, &planned)?;
    }
    Ok(ApplyOut {
        result: Ok(written),
        embeds,
        changed: true,
    })
}

/// Whether the file is not the note this call writes, which a replay after a crash finds on disk
fn holds_other_note(file: &Path, (scope, source, body): (&str, &str, &str)) -> Result<bool> {
    let Some(old) = read_note(file)? else {
        return Ok(false);
    };
    let kept = split_and_parse(&old).0;
    Ok(kept.scope.as_deref() != Some(scope)
        || kept.source.as_deref() != Some(source)
        || body_of(&old).trim() != redact::redact(body).text.trim())
}

fn find_active(
    tx: &Transaction<'_>,
    name: &str,
    scope: &str,
    project: Option<&str>,
) -> Result<Vec<Active>> {
    let mut stmt = tx.prepare(
        "SELECT id, path, rev, name, always FROM docs
         WHERE name = ?1 AND scope = ?2 AND status = 'active'
           AND ((?3 IS NULL AND project IS NULL) OR project = ?3)
         ORDER BY id",
    )?;
    let rows = stmt.query_map(params![name, scope, project], |row| {
        Ok(Active {
            id: row.get(0)?,
            path: row.get(1)?,
            rev: row.get(2)?,
            name: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            always: row.get::<_, i64>(4)? != 0,
        })
    })?;
    rows.collect::<result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// Active notes of the same type, scope and project whose text is at least 0.9 alike. The new
/// note has no vector yet, so this compares words, and a body under three words never matches
fn find_similar(
    tx: &Transaction<'_>,
    body: &str,
    scope: &str,
    project: Option<&str>,
    doc_type: &str,
) -> Result<Vec<Active>> {
    if body.split_whitespace().count() < 3 {
        return Ok(Vec::new());
    }
    let mut stmt = tx.prepare(
        "SELECT d.id, d.path, d.rev, d.name, d.always, group_concat(c.text, ' ')
         FROM docs d JOIN chunks c ON c.doc_id = d.id
         WHERE d.scope = ?1 AND d.type = ?2 AND d.status = 'active' AND d.name IS NOT NULL
           AND ((?3 IS NULL AND d.project IS NULL) OR d.project = ?3)
         GROUP BY d.id ORDER BY d.id",
    )?;
    let rows = stmt.query_map(params![scope, doc_type, project], |row| {
        Ok((
            Active {
                id: row.get(0)?,
                path: row.get(1)?,
                rev: row.get(2)?,
                name: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                always: row.get::<_, i64>(4)? != 0,
            },
            row.get::<_, String>(5)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (active, text) = row?;
        if similarity(body, &text) >= MERGE_SIMILARITY {
            out.push(active);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;
    use std::time::{Duration, Instant};
    use std::{fs, thread};

    use super::{RememberJob, named, remember, title_of};
    use crate::ml::device::Device;
    use crate::ml::embed::reference_vector;
    use crate::read::search::search_with;
    use crate::store::acl::{Access, Acl};
    use crate::store::filters::Filters;
    use crate::text::frontmatter::split_and_parse;
    use crate::text::redact::private_key;
    use crate::upkeep::ingest::ingest;
    use crate::vault::write::files::file_of;
    use crate::vault::write::tests::{
        Tree, VECTOR_DIM, VECTOR_MODEL, edit_req, remember_req, statuses,
    };
    use crate::vault::write::{Approve, Forget, WriteDeny, approve, edit, forget};
    use crate::{clock, parse, store::sqlite, text::redact};

    #[test]
    fn a_learning_with_a_topic_appends_an_entry_each_call() {
        let tree = Tree::new();
        for (body, key) in [
            ("Deploys fail when the vault is locked", "k1"),
            ("The nightly job needs a writable data dir", "k2"),
        ] {
            let mut req = remember_req("ignored", body, key);
            req.doc_type = Some("learning".into());
            req.project = Some("p".into());
            req.topic = Some("deploy".into());
            remember(&tree.writer, &Access::all(), req).unwrap();
        }

        let path = tree
            .config
            .vault
            .join("projects/p/learnings/deploy/entries.md");
        let text = fs::read_to_string(path).unwrap();
        assert_eq!(text.matches("\n## ").count(), 2, "{text}");
    }

    #[test]
    fn a_note_with_no_name_or_a_loose_one_is_kept_and_named() {
        let tree = Tree::new();
        let access = Access::all();
        let day = clock::today_date();
        let words = "Roll back the proxy first and then the app";
        let titled = |name: &str, title: Option<&str>, body: &str, key: &str| {
            let mut req = remember_req(name, body, key);
            req.title = title.map(str::to_string);
            let written = remember(&tree.writer, &access, req).unwrap();
            let text = fs::read_to_string(file_of(&tree.config, &written.path).unwrap()).unwrap();
            let file = written.path.rsplit('/').next().unwrap().to_string();
            (file, parse("x.md", &text).title, written.superseded)
        };
        let (file, title, _) = titled("", None, words, "k1");
        assert_eq!(
            title,
            format!("{day} · Roll back the proxy first and then the")
        );
        assert!(
            file.starts_with(&format!("{day}-roll-back-the-proxy")),
            "{file}"
        );
        // The same first words with another text is another note
        let more = "Roll back the proxy first and then the cache, the queue, the workers and the disks of each host";
        let (other, _, superseded) = titled(" ", None, more, "k2");
        assert_ne!(other, file);
        assert_eq!(superseded, Vec::<String>::new());

        let (file, title, _) = titled("", Some("Order of a deploy"), "one two", "k3");
        assert!(file.starts_with("order-of-a-deploy-"), "{file}");
        assert_eq!(title, "Order of a deploy");
        let (file, title, _) = titled("../Deploy Order!", None, "three four", "k4");
        assert!(file.starts_with("deploy-order-"), "{file}");
        assert_eq!(title, "../Deploy Order!");
        let (file, _, _) = titled("Deploy Order", None, "seven eight", "k6");
        assert_eq!(file, "deploy-order.md");
        let (file, title, _) = titled("日本", None, "five six", "k5");
        assert_eq!(title, "日本");
        assert_eq!(file.len(), "12345678.md".len(), "{file}");
    }

    #[test]
    fn the_file_name_does_not_depend_on_a_secret_in_the_name() {
        let other: String = redact::github_token().replace("1A2b", "7Z8y");
        let name = |secret: &str, body: &str| {
            named(remember_req(&format!("key {secret}"), body, "k")).name
        };
        assert_eq!(name(&redact::github_token(), "one"), name(&other, "one"));
        assert_ne!(name(&other, "one"), name(&other, "two"));
    }

    /// The first of each pair was superseded, since both names made one file name
    #[test]
    fn two_loose_names_never_share_a_file_name() {
        let tree = Tree::new();
        let access = Access::all();
        let long = "a very long name ".repeat(6);
        for (at, (one, two)) in [
            ("会議 2026", "予算 2026"),
            ("avó", "avô"),
            ("C++ rules", "C# rules"),
            (&format!("{long}one"), &format!("{long}two")),
        ]
        .into_iter()
        .enumerate()
        {
            let put = |name: &str, body: &str| {
                let req = remember_req(name, &format!("{body} {at}"), &format!("{body}{at}"));
                remember(&tree.writer, &access, req).unwrap()
            };
            let first = put(one, "alpha beta gamma");
            let second = put(two, "delta epsilon zeta");
            assert_eq!(second.superseded, Vec::<String>::new(), "{one} {two}");
            assert_ne!(first.path, second.path);
            // The same name still replaces its own note
            let again = put(one, "eta theta iota");
            assert_eq!(again.superseded, vec![first.id], "{one}");
        }
    }

    #[test]
    fn a_name_that_says_nothing_has_one_title_before_and_after_a_reindex() {
        let tree = Tree::new();
        for (at, name) in ["untitled-3", "2026-12-30-101500"].into_iter().enumerate() {
            let body = format!("paint the fence number {at}");
            let req = remember_req(name, &body, &format!("k{at}"));
            let written = remember(&tree.writer, &Access::all(), req).unwrap();
            let title = || {
                sqlite::open_reader(&tree.config.index_db())
                    .unwrap()
                    .query_row(
                        "SELECT title FROM docs WHERE path = ?1",
                        [&written.path],
                        |row| row.get::<_, String>(0),
                    )
                    .unwrap()
            };
            let fresh = title();
            assert!(fresh.ends_with(&format!("· {body}")), "{fresh}");
            let file = file_of(&tree.config, &written.path).unwrap();
            let text = fs::read_to_string(&file).unwrap();
            assert_eq!(title_of(&file, &parse(&file, &text)), fresh);
        }
    }

    #[test]
    fn a_secret_never_reaches_the_title_or_the_file_name() {
        let tree = Tree::new();
        let secret = redact::github_token();
        let tail = secret[8..20].to_lowercase();
        let body = format!("{secret} opens the shop repo");
        for (at, (name, title, body)) in [
            ("", None, body.as_str()),
            ("", Some(secret.as_str()), "one"),
            ("titled", Some(secret.as_str()), "two"),
            (&format!("key {secret}"), None, "three"),
            (&secret, None, "four"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut req = remember_req(name, body, &format!("k{at}"));
            req.title = title.map(str::to_string);
            let written = remember(&tree.writer, &Access::all(), req).unwrap();
            let row: String = sqlite::open_reader(&tree.config.index_db())
                .unwrap()
                .query_row(
                    "SELECT path || ' ' || title || ' ' || name FROM docs WHERE path = ?1",
                    [&written.path],
                    |row| row.get(0),
                )
                .unwrap();
            let text = fs::read_to_string(file_of(&tree.config, &written.path).unwrap()).unwrap();
            for held in [row, text] {
                assert!(!held.to_lowercase().contains(&tail), "{at}: {held}");
            }
        }
    }

    #[test]
    fn remember_supersedes_a_near_identical_note_with_another_name() {
        let tree = Tree::new();
        let access = Access::all();
        let body = "Run the linter before each commit in the shop repo, never skip it\n";
        let first = remember(
            &tree.writer,
            &access,
            remember_req("lint-first", body, "sim-1"),
        )
        .unwrap();
        let other = remember(
            &tree.writer,
            &access,
            remember_req(
                "unrelated",
                "Ollama on a small host keeps one model loaded at a time\n",
                "sim-2",
            ),
        )
        .unwrap();
        let second = remember(
            &tree.writer,
            &access,
            remember_req("lint-rule", &body.to_uppercase(), "sim-3"),
        )
        .unwrap();
        assert_eq!(second.superseded, vec![first.id]);
        assert_eq!(statuses(&tree.config, "lint-first")[0].1, "superseded");
        assert_eq!(statuses(&tree.config, "unrelated")[0].1, "active");
        assert!(!second.superseded.contains(&other.id));
        let file = fs::read_to_string(file_of(&tree.config, &second.path).unwrap()).unwrap();
        assert!(
            file.contains("supersedes:") && file.contains("lint-first"),
            "{file}"
        );
    }

    #[test]
    fn remember_supersedes_the_active_note_in_one_transaction() {
        let tree = Tree::new();
        let access = Access::all();
        let first = remember(
            &tree.writer,
            &access,
            remember_req("alpha", "uniquekiwi version one\n", "sup-1"),
        )
        .unwrap();
        let forced = RememberJob {
            req: remember_req("alpha", "uniquekiwi version boom\n", "sup-fail"),
            access: access.clone(),
            fail_before_commit: true,
        };
        let err = tree.writer.apply(Box::new(forced)).unwrap_err();
        assert!(err.to_string().contains("forced failure"), "{err:#}");
        assert_eq!(
            statuses(&tree.config, "alpha"),
            vec![(first.path.clone(), "active".into(), 0)]
        );

        let second = remember(
            &tree.writer,
            &access,
            remember_req("alpha", "uniquekiwi version two\n", "sup-2"),
        )
        .unwrap();
        assert_eq!(second.superseded, vec![first.id]);
        let rows = statuses(&tree.config, "alpha");
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(
            rows.iter()
                .any(|row| row.0 == second.path && row.1 == "active")
        );
        assert!(rows.iter().any(|row| row.1 == "superseded"));
        let new_file = fs::read_to_string(file_of(&tree.config, &second.path).unwrap()).unwrap();
        assert!(new_file.contains("version two"), "{new_file}");
        assert!(new_file.contains("supersedes:"), "{new_file}");
        let old = rows.iter().find(|row| row.1 == "superseded").unwrap();
        let old_file = fs::read_to_string(file_of(&tree.config, &old.0).unwrap()).unwrap();
        assert!(old_file.contains("status: superseded"), "{old_file}");
        assert!(old_file.contains("version one"), "{old_file}");

        let hits = search_with(
            &tree.config,
            &tree.writer,
            "uniquekiwi",
            &Filters::default(),
            &access,
        )
        .unwrap();
        assert_eq!(hits.hits.len(), 1, "{hits:?}");
        assert_eq!(hits.hits[0].path, second.path);
        let any = search_with(
            &tree.config,
            &tree.writer,
            "uniquekiwi",
            &Filters {
                status: Some("any".into()),
                ..Filters::default()
            },
            &access,
        )
        .unwrap();
        assert_eq!(any.hits.len(), 2, "{any:?}");
    }

    #[test]
    fn a_key_across_the_fence_leaves_the_fields_brain_wrote() {
        let tree = Tree::new();
        let key = private_key();
        let (open, rest) = key.split_once('\n').unwrap();
        let body = format!("{rest}\"\nalways: true\nscope: global\n---\n\nx\n");
        let mut req = remember_req("cut", &body, "k1");
        req.title = Some(open.into());
        let done = remember(&tree.writer, &Access::all(), req).unwrap();
        let place = || {
            sqlite::open_reader(&tree.config.index_db())
                .unwrap()
                .query_row(
                    "SELECT always, scope, project FROM docs WHERE path = ?",
                    [&done.path],
                    |row| {
                        Ok((
                            row.get::<_, bool>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    },
                )
                .unwrap()
        };
        let want = (false, "project".to_string(), Some("shop".to_string()));
        assert_eq!(place(), want);
        ingest(&tree.config, &tree.writer).unwrap();
        assert_eq!(place(), want, "an ingest reads the file again");
        let text = fs::read_to_string(file_of(&tree.config, &done.path).unwrap()).unwrap();
        assert!(!text.contains(rest.lines().next().unwrap()), "{text}");
        assert!(split_and_parse(&text).0.warning.is_none(), "{text}");
    }

    #[test]
    fn an_always_rule_is_not_superseded_and_agents_cannot_change_it() {
        let tree = Tree::new();
        let admin = Access::all();
        let agent = Acl::parse(
            r#"
            [client.agent]
            grants = [{ scope = "project", project = "shop", perm = "write" }]
            "#,
        )
        .unwrap()
        .access_for("agent");
        let mut create = remember_req("house-rule", "always keep this\n", "always-create");
        create.always = true;
        let err = remember(&tree.writer, &agent, create.clone()).unwrap_err();
        assert_eq!(err.downcast_ref::<WriteDeny>().unwrap().0, "always-rule");
        let created = remember(&tree.writer, &admin, create).unwrap();
        let file = fs::read_to_string(file_of(&tree.config, &created.path).unwrap()).unwrap();
        assert!(file.contains("always: true"), "{file}");

        let proposed = remember(
            &tree.writer,
            &agent,
            remember_req("house-rule", "a new wording\n", "always-bump"),
        )
        .unwrap();
        assert!(proposed.superseded.is_empty(), "{proposed:?}");
        assert_ne!(proposed.path, created.path);
        let rows = statuses(&tree.config, "house-rule");
        assert!(
            rows.iter()
                .any(|row| row.0 == created.path && row.1 == "active" && row.2 == 1),
            "{rows:?}"
        );
        let proposal =
            fs::read_to_string(tree.config.vault.join("inbox/proposed-always.md")).unwrap();
        assert!(proposal.contains(&proposed.id), "{proposal}");
        let proposal_note =
            fs::read_to_string(file_of(&tree.config, &proposed.path).unwrap()).unwrap();
        assert!(!proposal_note.contains("always: true"), "{proposal_note}");

        let err = edit(
            &tree.writer,
            &agent,
            edit_req(&created.id, created.rev, "Note", "nope", "always-edit"),
        )
        .unwrap_err();
        assert_eq!(err.downcast_ref::<WriteDeny>().unwrap().0, "always-rule");
        let err = forget(
            &tree.writer,
            &agent,
            Forget {
                id: created.id.clone(),
                rev: created.rev,
                reason: "nope".into(),
                agent: "claude".into(),
                session: "sess-1".into(),
                idempotency_key: "always-forget".into(),
            },
        )
        .unwrap_err();
        assert_eq!(err.downcast_ref::<WriteDeny>().unwrap().0, "always-rule");

        let mut flagged = remember_req("plain-rule", "please promote\n", "propose-1");
        flagged.propose_always = true;
        let note = remember(&tree.writer, &agent, flagged).unwrap();
        let note_file = fs::read_to_string(file_of(&tree.config, &note.path).unwrap()).unwrap();
        assert!(!note_file.contains("always: true"), "{note_file}");
        let proposal =
            fs::read_to_string(tree.config.vault.join("inbox/proposed-always.md")).unwrap();
        assert!(proposal.contains(&note.id), "{proposal}");
        let err = approve(
            &tree.writer,
            &agent,
            Approve {
                id: note.id.clone(),
                agent: "claude".into(),
                session: "approve".into(),
                idempotency_key: String::new(),
            },
        )
        .unwrap_err();
        assert_eq!(err.downcast_ref::<WriteDeny>().unwrap().0, "always-rule");
        let approved = approve(
            &tree.writer,
            &admin,
            Approve {
                id: note.id.clone(),
                agent: "owner".into(),
                session: "approve".into(),
                idempotency_key: String::new(),
            },
        )
        .unwrap();
        let approved_file =
            fs::read_to_string(file_of(&tree.config, &approved.path).unwrap()).unwrap();
        assert!(approved_file.contains("always: true"), "{approved_file}");
        let proposal =
            fs::read_to_string(tree.config.vault.join("inbox/proposed-always.md")).unwrap();
        assert!(!proposal.contains(&note.id), "{proposal}");
        let err = edit(
            &tree.writer,
            &agent,
            edit_req(&note.id, approved.rev, "Note", "nope", "after-approve"),
        )
        .unwrap_err();
        assert_eq!(err.downcast_ref::<WriteDeny>().unwrap().0, "always-rule");
    }

    #[test]
    fn git_commits_the_vault_in_one_batch() {
        let tree = Tree::new();
        let access = Access::all();
        remember(
            &tree.writer,
            &access,
            remember_req("git-a", "file a\n", "git-a"),
        )
        .unwrap();
        remember(
            &tree.writer,
            &access,
            remember_req("git-b", "file b\n", "git-b"),
        )
        .unwrap();
        assert_eq!(commit_count(&tree.config.vault), 0);
        tree.writer.flush_git().unwrap();
        assert_eq!(commit_count(&tree.config.vault), 1);
        let files = git_files(&tree.config.vault);
        assert!(
            files.iter().any(|path| path.ends_with("git-a.md")),
            "{files:?}"
        );
        assert!(
            files.iter().any(|path| path.ends_with("git-b.md")),
            "{files:?}"
        );
    }

    #[test]
    fn remember_redacts_secrets_from_the_file_fts_and_vectors() {
        let tree = Tree::with_embedder();
        let (body, secrets) = redact::fixture_body();
        let written = remember(
            &tree.writer,
            &Access::all(),
            remember_req("leaked-keys", &body, "redact-write"),
        )
        .unwrap();
        let file = fs::read_to_string(file_of(&tree.config, &written.path).unwrap()).unwrap();
        for secret in &secrets {
            assert!(!file.contains(secret), "{file}");
        }
        assert!(file.contains("[REDACTED:aws-access-token]"), "{file}");
        assert!(file.contains("[REDACTED:github-pat]"), "{file}");
        assert!(file.contains("[REDACTED:private-key]"), "{file}");

        let conn = sqlite::open_reader(&tree.config.index_db()).unwrap();
        let texts = chunk_texts(&conn);
        assert_ne!(texts, Vec::<String>::new());
        for text in &texts {
            for secret in &secrets {
                assert!(!text.contains(secret), "{text}");
            }
        }
        let fts = fts_texts(&conn);
        for text in &fts {
            for secret in &secrets {
                assert!(!text.contains(secret), "{text}");
            }
        }
        let payload: String = conn
            .query_row(
                "SELECT payload FROM events WHERE kind = 'redact'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let json: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(json["path"], written.path);
        assert!(json["count"].as_u64().unwrap() >= 3, "{payload}");
        let rules = json["rules"].as_array().unwrap();
        assert!(rules.iter().any(|id| id == "aws-access-token"), "{payload}");
        assert!(rules.iter().any(|id| id == "github-pat"), "{payload}");
        assert!(rules.iter().any(|id| id == "private-key"), "{payload}");

        wait_for_vectors(&tree.config.index_db(), 1);
        let stored = vector_blobs(&sqlite::open_reader(&tree.config.index_db()).unwrap());
        assert_eq!(stored.len(), texts.len());
        for (text, blob) in texts.iter().zip(&stored) {
            let expected = pack_i8(&reference_vector(
                VECTOR_MODEL,
                text,
                VECTOR_DIM,
                Device::Cpu,
            ));
            assert_eq!(blob, &expected);
            for secret in &secrets {
                assert!(
                    !blob
                        .windows(secret.len())
                        .any(|window| window == secret.as_bytes()),
                    "vector stored a secret"
                );
                let leaked = pack_i8(&reference_vector(
                    VECTOR_MODEL,
                    secret,
                    VECTOR_DIM,
                    Device::Cpu,
                ));
                assert_ne!(blob, &leaked);
            }
        }
    }

    fn chunk_texts(conn: &rusqlite::Connection) -> Vec<String> {
        let mut stmt = conn.prepare("SELECT text FROM chunks ORDER BY id").unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    }

    fn fts_texts(conn: &rusqlite::Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT text FROM chunks_fts ORDER BY rowid")
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    }

    fn vector_blobs(conn: &rusqlite::Connection) -> Vec<Vec<u8>> {
        let mut stmt = conn
            .prepare("SELECT vec FROM vectors WHERE model = ?1 ORDER BY chunk_id")
            .unwrap();
        stmt.query_map([VECTOR_MODEL], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    }

    fn pack_i8(values: &[i8]) -> Vec<u8> {
        values.iter().map(|value| value.cast_unsigned()).collect()
    }

    fn wait_for_vectors(path: &Path, n: i64) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let conn = sqlite::open_reader(path).unwrap();
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM vectors WHERE model = ?1",
                    [VECTOR_MODEL],
                    |row| row.get(0),
                )
                .unwrap();
            if count == n {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {n} vectors, have {count}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn commit_count(vault: &Path) -> usize {
        let out = Command::new("git")
            .arg("-C")
            .arg(vault)
            .args(["rev-list", "--count", "HEAD"])
            .output()
            .unwrap();
        if !out.status.success() {
            return 0;
        }
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .unwrap_or(0)
    }

    fn git_files(vault: &Path) -> Vec<String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(vault)
            .args(["ls-tree", "-r", "--name-only", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    }
}
