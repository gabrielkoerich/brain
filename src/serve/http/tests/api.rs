use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use std::{fs, thread};

use anyhow::Result;
use rusqlite::Connection;

use super::{
    Tree, call, paths_of, post, request, request_with, upload, writable_tree, write, write_acl,
    written,
};
use crate::config::{Config, RerankModel, Source};
use crate::ml::device::{Device, gpu_present};
use crate::ml::embed::{Embedder, GemmaEmbedder};
use crate::ml::gpu::Probe;
use crate::ml::rerank::Reranker;
use crate::read::context::SessionContext;
use crate::read::search::{Note, SearchResponse};
use crate::serve::http::remote::send;
use crate::serve::http::spawn;
use crate::store::acl::Access;
use crate::store::db::Writer;
use crate::store::filters::{Asker, Filters};
use crate::store::index::Tail;
use crate::store::sqlite::Db;
use crate::store::vector::hold;
use crate::testing::{BLOCKED, NO_WAIT};
use crate::text::redact::private_key;
use crate::vault::inbox::tests::docx_of;
use crate::vault::session::{PushResult, Seen, Spool, SpooledWrite};
use crate::vault::write::{Handoff, Remember};
use crate::{
    client::send,
    clock, config,
    ml::embed,
    read::search,
    serve::token,
    store::{db, jobs, sqlite, vector},
    testing,
    upkeep::{consolidate, ingest},
    vault::{daily, purge, session, write},
};

fn write_rates_file(tree: &Tree, date: &str) {
    let text = format!(
        "{{\"amount\":1.0,\"base\":\"USD\",\"date\":\"{date}\",\"rates\":{{\"BRL\":5.0}}}}"
    );
    fs::write(tree.config.data_dir.join("rates.json"), text).unwrap();
}

fn health_json(base: &str) -> serde_json::Value {
    let (status, body) = request(base, None, "/health");
    assert_eq!(status, 200, "{body}");
    serde_json::from_str(&body).unwrap()
}

#[test]
fn health_is_ok_with_healthy_jobs_and_shows_the_rates_date() {
    let tree = Tree::new();
    let writer = Writer::open(&tree.config).unwrap();
    ingest::ingest(&tree.config, &writer).unwrap();
    write_rates_file(&tree, "2020-01-01");
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let health = health_json(&server.base());
    assert_eq!(health["ok"], true, "{health}");
    assert_eq!(health["status"], "ok", "{health}");
    assert!(health["chunks"].as_i64().unwrap() > 0, "{health}");
    assert_eq!(health["vector_share"], 0.0, "{health}");
    assert_eq!(health["rates"]["date"], "2020-01-01", "{health}");
    assert_eq!(health["rates"]["stale"], true, "{health}");
    assert!(health["jobs"]["ingest"]["last_ok"].is_number(), "{health}");
    assert!(health["jobs"]["ingest"]["last_error"].is_null(), "{health}");
}

#[test]
fn health_says_cpu_no_gpu_on_a_host_without_a_card() {
    if gpu_present(Path::new("/dev")) {
        eprintln!("skipped: this host has an NVIDIA card");
        return;
    }
    let tree = Tree::new();
    let device = Device::auto();
    assert_eq!(device, Device::Cpu);
    let writer = Writer::spawn_configured(
        &tree.config,
        Some(Box::new(GemmaEmbedder::that_never_loads(
            device,
            tree.config.gpu.embed_bytes(),
        ))),
        None,
        Some(Probe::new(&tree.config.gpu)),
    )
    .unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let health = loop {
        let health = health_json(&server.base());
        if !health["embed"]["device"].is_null() {
            break health;
        }
        assert!(Instant::now() < deadline, "no embed in {health}");
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(health["embed"]["model"], embed::MODEL_NAME, "{health}");
    assert_eq!(health["embed"]["device"], "cpu (no gpu)", "{health}");
    assert_eq!(health["embed"]["vram_cap_mb"], 3072, "{health}");
    assert!(health["embed"]["chunks_per_sec"].is_null(), "{health}");
}

#[test]
fn a_reranker_folder_that_does_not_exist_serves_search_unranked_and_shows_in_health() {
    let mut tree = Tree::new();
    let folder = tree.dir.path().join("no-such-reranker");
    let model = RerankModel::parse(&folder.display().to_string()).unwrap();
    tree.config.search.reranker = Some(model.clone());
    let owner = token::add(&tree.config, "owner").unwrap();
    let writer = Writer::spawn_configured(
        &tree.config,
        None,
        Some(Box::new(db::configured_reranker(&tree.config, Device::Cpu))),
        None,
    )
    .unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();

    let (status, body) = request(&base, Some(&owner), "/api/search?q=publicword");
    assert_eq!(status, 200, "{body}");
    let found: SearchResponse = serde_json::from_str(&body).unwrap();
    assert!(found.hits.len() > 1, "{body}");
    assert!(!found.reranked, "{body}");

    let deadline = Instant::now() + Duration::from_secs(30);
    let health = loop {
        let health = health_json(&base);
        if health["rerank"] == "off (load failed)" {
            break health;
        }
        assert!(Instant::now() < deadline, "no failed reranker in {health}");
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(health["rerank_model"], model.spec(), "{health}");
    assert_eq!(health["ok"], true, "{health}");
}

#[test]
fn a_missing_git_degrades_health_with_the_git_error() {
    let tree = Tree::new();
    let writer = Writer::open(&tree.config).unwrap();
    writer
        .jobs()
        .set_git_program("brain-test-no-such-git-program");
    let server = spawn(
        tree.config.clone(),
        writer.clone(),
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    write::remember(
        &writer,
        &Access::all(),
        Remember {
            name: "git-note".into(),
            title: None,
            body: "a note body".into(),
            doc_type: None,
            scope: "global".into(),
            project: None,
            topic: None,
            agent: "test".into(),
            session: "s1".into(),
            idempotency_key: "k1".into(),
            propose_always: false,
            always: false,
        },
    )
    .unwrap();
    assert!(writer.flush_git().is_err());
    let health = health_json(&server.base());
    assert_eq!(health["ok"], true, "{health}");
    assert_eq!(health["status"], "degraded", "{health}");
    let error = health["jobs"]["git"]["last_error"]["message"]
        .as_str()
        .unwrap();
    assert!(error.starts_with("NotFound: "), "{error}");
    assert!(!error.contains("a note body"), "{error}");
}

#[test]
fn a_missing_source_path_is_reported_and_the_server_stays_up() {
    let tree = Tree::new();
    let mut config = tree.config.clone();
    config.sources.push(Source {
        name: "gone".into(),
        path: tree.dir.path().join("gone"),
        ..config.sources[0].clone()
    });
    let writer = Writer::open(&config).unwrap();
    ingest::ingest(&config, &writer).unwrap();
    let server = spawn(config, writer, &tree.acl, "127.0.0.1:0".parse().unwrap()).unwrap();
    let health = health_json(&server.base());
    assert_eq!(health["status"], "degraded", "{health}");
    let missing = health["jobs"]["ingest"]["missing"][0].as_str().unwrap();
    assert!(missing.starts_with("gone: "), "{missing}");
    assert!(missing.ends_with("gone"), "{missing}");
    assert!(health["jobs"]["ingest"]["last_ok"].is_u64(), "{health}");
}

#[test]
fn only_the_owner_token_gets_a_search_trace() {
    let tree = Tree::new();
    let agent = token::add(&tree.config, "agent").unwrap();
    let owner = token::add(&tree.config, "owner").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();

    let (status, body) = request(&base, Some(&agent), "/api/search?q=publicword&trace=true");
    assert_eq!(status, 200, "{body}");
    let found: SearchResponse = serde_json::from_str(&body).unwrap();
    assert!(found.trace.is_none(), "an agent got a trace: {body}");
    assert!(!body.contains("\"lists\""), "{body}");
    assert_eq!(found.hits.len(), 2, "the agent's hits are its own: {body}");

    let (status, body) = request(&base, Some(&owner), "/api/search?q=publicword&trace=true");
    assert_eq!(status, 200, "{body}");
    let found: SearchResponse = serde_json::from_str(&body).unwrap();
    let record = found.trace.expect("the owner asked for the trace");
    assert_eq!(record.caller, Asker::Http);
    let notes = record
        .lists
        .iter()
        .find(|list| list.name == "notes")
        .expect("the notes list ran");
    assert!(notes.rows > 0, "{body}");

    let (status, body) = request(&base, Some(&owner), "/api/search?q=publicword");
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains("\"trace\""), "nobody asked: {body}");
}

#[test]
fn only_the_owner_purges_and_only_with_a_confirm_that_names_the_doc() {
    let tree = Tree::new();
    let agent = token::add(&tree.config, "agent").unwrap();
    let owner = token::add(&tree.config, "owner").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();
    let file = tree.config.vault.join("global/rule.md");
    let target = serde_json::json!({ "target": "vault/global/rule.md" });

    let (status, body) = post(&base, Some(&agent), "/api/admin/purge", &target);
    assert_eq!(status, 403, "{body}");
    let mut confirmed = target.clone();
    confirmed["confirm"] = "vault/global/rule.md".into();
    let (status, body) = post(&base, Some(&agent), "/api/admin/purge", &confirmed);
    assert_eq!(status, 403, "{body}");
    assert!(file.is_file());

    let (status, body) = post(&base, Some(&owner), "/api/admin/purge", &target);
    assert_eq!(status, 200, "{body}");
    let asked: purge::Purged = serde_json::from_str(&body).unwrap();
    assert!(!asked.purged, "{body}");
    assert_eq!(asked.plan.title, "Global rule", "{body}");
    assert!(
        file.is_file(),
        "a call with no confirm only answers the plan"
    );

    let mut wrong = target.clone();
    wrong["confirm"] = "vault/projects/shop/public.md".into();
    let (status, body) = post(&base, Some(&owner), "/api/admin/purge", &wrong);
    assert_eq!(status, 400, "{body}");
    assert!(file.is_file());

    let hidden = serde_json::json!({
        "target": "notes/journal/hidden.md",
        "confirm": "notes/journal/hidden.md",
    });
    let (status, body) = post(&base, Some(&owner), "/api/admin/purge", &hidden);
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("Delete"), "{body}");
    assert!(
        tree.dir
            .path()
            .join("webapp/md/journal/hidden.md")
            .is_file()
    );

    let mut confirmed = target;
    confirmed["confirm"] = asked.plan.id.into();
    let (status, body) = post(&base, Some(&owner), "/api/admin/purge", &confirmed);
    assert_eq!(status, 200, "{body}");
    let done: purge::Purged = serde_json::from_str(&body).unwrap();
    assert!(done.purged, "{body}");
    assert!(!file.exists());
    let (status, body) = request(&base, Some(&owner), "/api/search?q=everyone");
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains("global/rule.md"), "{body}");
}

#[test]
fn writes_follow_the_token() {
    let tree = Tree::new();
    let agent = token::add(&tree.config, "agent").unwrap();
    let owner = token::add(&tree.config, "owner").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();
    let hidden = tree
        .config
        .source("notes")
        .unwrap()
        .path
        .join("journal/hidden.md");
    let original = fs::read_to_string(&hidden).unwrap();

    let (status, body) = post(
        &base,
        Some(&agent),
        "/api/remember",
        &serde_json::json!({
            "name": "api-rule",
            "body": "always from an agent\n",
            "type": "feedback",
            "scope": "project",
            "project": "shop",
            "agent": "claude",
            "session": "s1",
            "idempotency_key": "api-always",
            "always": true
        }),
    );
    assert_eq!(status, 403, "{body}");

    let (status, body) = post(
        &base,
        Some(&agent),
        "/api/remember",
        &serde_json::json!({
            "name": "api-note",
            "body": "## Note\n\nzoomalpha one\n",
            "type": "feedback",
            "scope": "project",
            "project": "shop",
            "agent": "claude",
            "session": "s1",
            "idempotency_key": "api-1"
        }),
    );
    assert_eq!(status, 200, "{body}");
    let first = written(&body);
    let (status, body) = post(
        &base,
        Some(&agent),
        "/api/remember",
        &serde_json::json!({
            "name": "api-note",
            "body": "## Note\n\nzoomalpha two\n",
            "type": "feedback",
            "scope": "project",
            "project": "shop",
            "agent": "claude",
            "session": "s1",
            "idempotency_key": "api-1"
        }),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(written(&body), first);
    let note_file = tree
        .config
        .vault
        .join(first.path.split_once('/').unwrap().1);
    let text = fs::read_to_string(&note_file).unwrap();
    assert!(text.contains("zoomalpha one"), "{text}");
    assert!(!text.contains("zoomalpha two"), "{text}");

    let (status, body) = post(
        &base,
        Some(&agent),
        "/api/remember",
        &serde_json::json!({
            "name": "api-note",
            "body": "## Note\n\nzoomalpha three\n",
            "type": "feedback",
            "scope": "project",
            "project": "shop",
            "agent": "claude",
            "session": "s1",
            "idempotency_key": "api-2"
        }),
    );
    assert_eq!(status, 200, "{body}");
    let second = written(&body);
    assert_eq!(second.superseded, vec![first.id]);
    let (status, body) = request(&base, Some(&agent), "/api/search?q=zoomalpha");
    assert_eq!(status, 200, "{body}");
    assert_eq!(paths_of(&body), vec![second.path.clone()]);

    let (status, body) = post(
        &base,
        Some(&agent),
        "/api/edit",
        &serde_json::json!({
            "id": second.id,
            "rev": second.rev + 1,
            "section": "Note",
            "body": "zoomalpha four",
            "agent": "claude",
            "session": "s1",
            "idempotency_key": "api-edit-stale"
        }),
    );
    assert_eq!(status, 409, "{body}");
    let (status, body) = post(
        &base,
        Some(&agent),
        "/api/edit",
        &serde_json::json!({
            "id": second.id,
            "rev": second.rev,
            "section": "Note",
            "body": "zoomalpha four",
            "agent": "claude",
            "session": "s1",
            "idempotency_key": "api-edit"
        }),
    );
    assert_eq!(status, 200, "{body}");
    let edited = written(&body);
    assert_eq!(edited.rev, second.rev + 1);

    let (status, hits) = request(&base, Some(&owner), "/api/search?q=secretword");
    assert_eq!(status, 200, "{hits}");
    let hit: SearchResponse = serde_json::from_str(&hits).unwrap();
    let (status, note) = request(
        &base,
        Some(&owner),
        &format!("/api/docs/{}", hit.hits[0].id),
    );
    assert_eq!(status, 200, "{note}");
    let note: Note = serde_json::from_str(&note).unwrap();
    let (status, body) = post(
        &base,
        Some(&owner),
        "/api/edit",
        &serde_json::json!({
            "id": note.id,
            "rev": note.rev,
            "section": "Note",
            "body": "changed",
            "agent": "owner",
            "session": "s1",
            "idempotency_key": "api-external"
        }),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(fs::read_to_string(&hidden).unwrap(), original);

    let (status, body) = post(
        &base,
        Some(&agent),
        "/api/remember",
        &serde_json::json!({
            "name": "api-rule",
            "body": "please promote this rule\n",
            "type": "feedback",
            "scope": "project",
            "project": "shop",
            "agent": "claude",
            "session": "s1",
            "idempotency_key": "api-propose",
            "propose_always": true
        }),
    );
    assert_eq!(status, 200, "{body}");
    let proposed = written(&body);
    let proposed_file = tree
        .config
        .vault
        .join(proposed.path.split_once('/').unwrap().1);
    let proposed_text = fs::read_to_string(&proposed_file).unwrap();
    assert!(!proposed_text.contains("always: true"), "{proposed_text}");
    let inbox = fs::read_to_string(tree.config.vault.join("inbox/proposed-always.md")).unwrap();
    assert!(inbox.contains(&proposed.id), "{inbox}");
    let (status, body) = post(
        &base,
        Some(&agent),
        "/api/rules/approve",
        &serde_json::json!({
            "id": proposed.id,
            "agent": "claude",
            "session": "s1"
        }),
    );
    assert_eq!(status, 403, "{body}");
    let (status, body) = post(
        &base,
        Some(&owner),
        "/api/rules/approve",
        &serde_json::json!({
            "id": proposed.id,
            "agent": "owner",
            "session": "approve"
        }),
    );
    assert_eq!(status, 200, "{body}");
    let approved = written(&body);
    let approved_text = fs::read_to_string(&proposed_file).unwrap();
    assert!(approved_text.contains("always: true"), "{approved_text}");
    let inbox = fs::read_to_string(tree.config.vault.join("inbox/proposed-always.md")).unwrap();
    assert!(!inbox.contains(&proposed.id), "{inbox}");
    let (status, body) = post(
        &base,
        Some(&agent),
        "/api/forget",
        &serde_json::json!({
            "id": proposed.id,
            "rev": approved.rev,
            "reason": "nope",
            "agent": "claude",
            "session": "s1",
            "idempotency_key": "api-forget-always"
        }),
    );
    assert_eq!(status, 403, "{body}");

    let (status, body) = post(
        &base,
        Some(&agent),
        "/api/handoff",
        &serde_json::json!({
            "project": "shop",
            "body": "shift note\n",
            "agent": "claude",
            "session": "s1",
            "idempotency_key": "api-hand"
        }),
    );
    assert_eq!(status, 200, "{body}");
    let hand = written(&body);
    let hand_text =
        fs::read_to_string(tree.config.vault.join(hand.path.split_once('/').unwrap().1)).unwrap();
    assert!(hand_text.contains("shift note"), "{hand_text}");
    let (status, body) = post(
        &base,
        Some(&agent),
        "/api/handoff",
        &serde_json::json!({
            "project": "tenor",
            "body": "other shift\n",
            "agent": "claude",
            "session": "s1",
            "idempotency_key": "api-hand-tenor"
        }),
    );
    assert_eq!(status, 403, "{body}");
}

#[test]
fn context_returns_project_rules_and_hides_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let data = dir.path().join("data");
    fs::create_dir_all(&data).unwrap();
    write(
        &vault.join("global/never-rm.md"),
        "---\nname: never-rm\ntitle: never-rm\nscope: global\nalways: true\n---\n\nUse trash. Never rm.\n",
    );
    write(
        &vault.join("global/profile.md"),
        "---\nname: profile\ntype: user\nscope: global\n---\n\nI live in Springfield.\n",
    );
    write(
        &vault.join("projects/infra/always-scripts.md"),
        "---\nname: scripts\ntitle: infra-scripts\nscope: project\nproject: infra\nalways: true\n---\n\nScripts must be idempotent.\n",
    );
    write(
        &vault.join("projects/infra/memory/index.md"),
        "---\nname: index\ntitle: Infra memory\nscope: project\nproject: infra\n---\n\nServers, backups, certificates.\n",
    );
    write(
        &vault.join("projects/infra/handoff.md"),
        "---\nname: handoff\ntype: handoff\nscope: project\nproject: infra\n---\n\nThe certificate renewal is next.\n",
    );
    write(
        &vault.join("projects/webapp/always-emails.md"),
        "---\nname: emails\ntitle: never-log-emails\nscope: project\nproject: webapp\nalways: true\n---\n\nNever log user emails.\n",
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
        "#,
        vault = vault.display(),
        data = data.display(),
    ))
    .unwrap();
    ingest::run(&config).unwrap();
    let acl = dir.path().join("acl.toml");
    write_acl(
        &acl,
        r#"
        [client.agent]
        grants = [
          { scope = "global", perm = "read" },
          { scope = "project", project = "*", perm = "write" },
        ]
        "#,
    );
    let agent = token::add(&config, "agent").unwrap();
    let writer = Writer::open(&config).unwrap();
    let server = spawn(config, writer, &acl, "127.0.0.1:0".parse().unwrap()).unwrap();
    let base = server.base();

    let (status, body) = request(&base, None, "/api/context?project=infra");
    assert_eq!(status, 401, "{body}");
    let (status, body) = request(&base, Some(&agent), "/api/context?project=infra");
    assert_eq!(status, 200, "{body}");
    let ctx: SessionContext = serde_json::from_str(&body).unwrap();
    assert!(ctx.text.contains("Use trash. Never rm."), "{body}");
    assert!(ctx.text.contains("Scripts must be idempotent."), "{body}");
    assert!(ctx.text.contains("I live in Springfield."), "{body}");
    assert!(
        ctx.text.contains("Servers, backups, certificates."),
        "{body}"
    );
    assert!(
        ctx.text.contains("The certificate renewal is next."),
        "{body}"
    );
    assert!(!ctx.text.contains("Never log user emails."), "{body}");
    let always = ctx.text.find("# Always").unwrap();
    let profile = ctx.text.find("# Profile").unwrap();
    let memory = ctx.text.find("# Memory").unwrap();
    let handoff = ctx.text.find("# Handoff").unwrap();
    assert!(
        always < profile && profile < memory && memory < handoff,
        "{body}"
    );
    assert_eq!(ctx.project, "infra");
    assert_eq!(ctx.lines, ctx.text.lines().count());

    let (status, body) = request(&base, Some(&agent), "/api/context?project=webapp");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("Never log user emails."), "{body}");
    assert!(!body.contains("Scripts must be idempotent."), "{body}");
}

#[test]
fn a_new_session_reaches_the_server_once_and_a_changed_one_is_stored_again() {
    let tree = Tree::new();
    let owner = token::add(&tree.config, "owner").unwrap();
    let reader = token::add(&tree.config, "reader").unwrap();
    let scoped = token::add(&tree.config, "agent").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();

    let (status, body) = request(&base, Some(&scoped), "/api/sessions");
    assert_eq!(status, 403, "{body}");
    let (status, body) = request(&base, None, "/api/sessions");
    assert_eq!(status, 401, "{body}");
    let (status, body) = request(&base, Some(&reader), "/api/sessions");
    assert_eq!(status, 403, "{body}");
    let (status, body) = request(&base, Some(&owner), "/api/sessions");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, "[]");

    let push = serde_json::json!({
        "agent": "claude",
        "id": "sess-1",
        "hash": "abc",
        "mtime": 10,
        "text": "# hello\n",
        "started": "2026-10-29T00:00:00Z"
    });
    let (status, body) = post(&base, Some(&reader), "/api/sessions", &push);
    assert_eq!(status, 403, "{body}");
    let (status, body) = post(&base, Some(&scoped), "/api/sessions", &push);
    assert_eq!(status, 403, "{body}");
    let (status, body) = post(&base, Some(&owner), "/api/sessions", &push);
    assert_eq!(status, 200, "{body}");
    let first: PushResult = serde_json::from_str(&body).unwrap();
    assert!(first.written, "{body}");
    assert!(!first.ignored, "{body}");

    let (status, body) = post(&base, Some(&owner), "/api/sessions", &push);
    assert_eq!(status, 200, "{body}");
    let again: PushResult = serde_json::from_str(&body).unwrap();
    assert!(!again.written, "{body}");

    let (status, body) = post(
        &base,
        Some(&owner),
        "/api/sessions",
        &serde_json::json!({
            "agent": "claude",
            "id": "sess-1",
            "hash": "def",
            "mtime": 11,
            "text": "# hello changed\n",
            "started": "2026-10-29T00:00:00Z"
        }),
    );
    assert_eq!(status, 200, "{body}");
    let changed: PushResult = serde_json::from_str(&body).unwrap();
    assert!(changed.written, "{body}");
    let stored =
        fs::read_to_string(tree.config.raw_dir().join("claude/2026-10/sess-1.md")).unwrap();
    assert_eq!(stored, "# hello changed\n");

    let append = |prev: &[u8]| {
        serde_json::json!({
            "agent": "claude",
            "id": "sess-1",
            "hash": "ghi",
            "mtime": 12,
            "text": "\n## user\n\nmore\n",
            "append": true,
            "prev_hash": Tail::of(prev).to_string()
        })
    };
    let (status, body) = post(&base, Some(&owner), "/api/sessions", &append(b"# other\n"));
    assert_eq!(status, 409, "{body}");
    let (status, body) = post(
        &base,
        Some(&owner),
        "/api/sessions",
        &append(b"# hello changed\n"),
    );
    assert_eq!(status, 200, "{body}");
    let stored =
        fs::read_to_string(tree.config.raw_dir().join("claude/2026-10/sess-1.md")).unwrap();
    assert_eq!(stored, "# hello changed\n\n## user\n\nmore\n");

    // The checkpoint is queued, so the list sees it once the writer gets to it
    let until = Instant::now() + NO_WAIT;
    let rows = loop {
        let (status, body) = request(&base, Some(&owner), "/api/sessions?id=claude:sess-1");
        assert_eq!(status, 200, "{body}");
        let rows: Vec<Seen> = serde_json::from_str(&body).unwrap();
        if rows.first().is_some_and(|row| row.hash == "ghi") || Instant::now() > until {
            break rows;
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].id.as_str(), rows[0].hash.as_str()),
        ("claude:sess-1", "ghi")
    );

    let (status, body) = post(
        &base,
        Some(&owner),
        "/api/sessions",
        &serde_json::json!({
            "agent": "pi",
            "id": "x",
            "hash": "h",
            "mtime": 1,
            "text": "nope"
        }),
    );
    assert_eq!(status, 400, "{body}");
}

/// Clients that may push: the owner, one project, every project, and one project beside `global`
const PUSHERS: &str = r#"
[client.owner]
grants = [{ scope = "*", perm = "admin" }]
[client.shop]
grants = [{ scope = "project", project = "shop", perm = "admin" }]
[client.projects]
grants = [{ scope = "project", perm = "admin" }]
[client.mixed]
grants = [{ scope = "global", perm = "admin" }, { scope = "project", project = "shop", perm = "write" }]
"#;

fn session_push(id: &str, started: &str, front: &str) -> serde_json::Value {
    serde_json::json!({
        "agent": "claude", "id": id, "hash": format!("h-{id}"), "mtime": 1, "started": started,
        "text": format!("---\ntype: session\n{front}---\n\n# {id}\n\n## user\n\n{front}\n"),
    })
}

#[test]
fn a_push_needs_a_grant_on_the_session_it_sends_and_on_the_one_it_replaces() {
    let tree = Tree::new();
    write_acl(&tree.acl, PUSHERS);
    let tokens = ["owner", "shop", "projects", "mixed"]
        .map(|client| (client, token::add(&tree.config, client).unwrap()));
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();
    let raw = tree.config.raw_dir().join("claude");
    let send = |client: &str, path: &str, body: &serde_json::Value| {
        let token = &tokens.iter().find(|(name, _)| *name == client).unwrap().1;
        post(&base, Some(token), path, body).0
    };
    let month = "2026-10-29T00:00:00Z";

    let shop = "scope: project\nproject: shop\n";
    let tenor = "scope: project\nproject: tenor\n";
    let places = [
        (shop, ["owner", "shop", "projects", "mixed"].as_slice()),
        (tenor, &["owner", "projects"]),
        // A session of no project, and one whose frontmatter never closes
        ("scope: project\n", &["owner", "projects"]),
        ("scope: global\n", &["owner", "mixed"]),
        ("scope: personal\nproject: shop\n", &["owner"]),
        ("project: shop\nproject: [\n", &["owner", "projects"]),
    ];
    for (at, (front, may)) in places.iter().enumerate() {
        for (client, _) in &tokens {
            let id = format!("{client}-{at}");
            let status = send(client, "/api/sessions", &session_push(&id, month, front));
            let wanted = if may.contains(client) { 200 } else { 403 };
            assert_eq!(status, wanted, "{client} {front}");
            assert_eq!(
                raw.join(format!("2026-10/{id}.md")).exists(),
                wanted == 200,
                "{client} {front}"
            );
        }
    }

    // A stored session keeps its own grants, whatever the next push of its id says
    let held = session_push("held", month, tenor);
    assert_eq!(send("owner", "/api/sessions", &held), 200);
    let file = raw.join("2026-10/held.md");
    let before = fs::read_to_string(&file).unwrap();
    let grow = |id: &str, old: &str, more: &str| {
        serde_json::json!({
            "agent": "claude", "id": id, "hash": "h2", "mtime": 2, "text": more,
            "append": true, "prev_hash": Tail::of(old.as_bytes()).to_string(),
        })
    };
    let ignore = |id: &str| serde_json::json!({ "agent": "claude", "id": id, "hash": "ignored", "mtime": 9, "ignore": true });
    let more = "\n## user\n\nmore\n";
    for (path, body) in [
        ("/api/sessions", session_push("held", month, shop)),
        (
            "/api/sessions",
            session_push("held", "2026-11-01T00:00:00Z", shop),
        ),
        ("/api/sessions", grow("held", &before, more)),
        ("/api/sessions", ignore("held")),
        (
            "/api/distill",
            serde_json::json!({ "agent": "claude", "id": "held" }),
        ),
    ] {
        assert_eq!(send("shop", path, &body), 403, "{body}");
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), before);
    assert!(!raw.join("2026-11/held.md").exists());
    assert_eq!(
        send("projects", "/api/sessions", &grow("held", &before, more)),
        200
    );

    // An ignored session was never stored, so it has no project to need a grant on
    assert_eq!(send("shop", "/api/sessions", &ignore("scratch")), 200);
    let own = fs::read_to_string(raw.join("2026-10/shop-0.md")).unwrap();
    assert_eq!(
        send("shop", "/api/sessions", &grow("shop-0", &own, more)),
        200
    );
    let distill = serde_json::json!({ "agent": "claude", "id": "shop-0" });
    assert_eq!(send("shop", "/api/distill", &distill), 200);

    // An append that closes the frontmatter would give the session another place
    let open = "---\ntype: session\n";
    let mut body = session_push("open", month, "");
    body["text"] = open.into();
    assert_eq!(send("projects", "/api/sessions", &body), 200);
    let closing = grow("open", open, "scope: global\n---\n");
    assert_eq!(send("projects", "/api/sessions", &closing), 403);

    // Only the owner replaces a session that is not text
    fs::write(raw.join("2026-10/shop-0.md"), [0xff, 0xfe]).unwrap();
    let again = session_push("shop-0", month, shop);
    assert_eq!(send("shop", "/api/sessions", &again), 403);
    assert_eq!(send("owner", "/api/sessions", &again), 200);
}

#[test]
fn a_queued_push_the_token_may_not_make_is_kept_aside_and_the_others_land() {
    let tree = Tree::new();
    write_acl(&tree.acl, PUSHERS);
    let shop = token::add(&tree.config, "shop").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let state = tree.dir.path().join("state");
    let spool = Spool::new(state.clone());
    for (id, project) in [("one", "shop"), ("two", "tenor"), ("three", "shop")] {
        let front = format!("scope: project\nproject: {project}\n");
        let push = session_push(id, "2026-10-29T00:00:00Z", &front);
        spool.store(&serde_json::from_value(push).unwrap()).unwrap();
    }
    let stats = session::flush(&server.base(), &shop, &spool);
    assert_eq!((stats.flushed, stats.rejected), (2, 1), "{stats:?}");
    assert_eq!(spool.status().count, 0);
    assert!(state.join("spool/rejected/claude/two.json").is_file());
}

#[test]
fn health_counts_the_notes_with_a_wrong_scope_until_they_are_mended() {
    let tree = Tree::new();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer.clone(),
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let notes = ["a", "b", "c"].map(|name| tree.config.vault.join(format!("notes/{name}.md")));
    for note in &notes {
        write(note, "---\nscope: Privat\n---\n\nword\n");
    }
    let count = || health_json(&server.base())["wrong_scopes"].clone();
    ingest::ingest(&tree.config, &writer).unwrap();
    assert_eq!(count(), 3);
    write(&notes[0], "---\nscope: personal\n---\n\nword\n");
    ingest::ingest_paths(&tree.config, &writer, &notes[..1]).unwrap();
    assert_eq!(count(), 2);
    fs::remove_file(&notes[1]).unwrap();
    ingest::ingest(&tree.config, &writer).unwrap();
    assert_eq!(count(), 1);
}

#[test]
fn a_pushed_session_is_never_an_always_rule() {
    let tree = Tree::new();
    let owner = token::add(&tree.config, "owner").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer.clone(),
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();

    let (status, body) = post(
        &base,
        Some(&owner),
        "/api/sessions",
        &serde_json::json!({
            "agent": "claude",
            "id": "ruled",
            "hash": "h",
            "mtime": 1,
            "text": "---\ntype: session\nscope: project\nproject: shop\nalways: true\n---\n\n# Ruled\n\n## user\n\nsessionrule words\n",
            "started": "2026-10-29T00:00:00Z"
        }),
    );
    assert_eq!(status, 200, "{body}");
    ingest::ingest(&tree.config, &writer).unwrap();
    let conn = sqlite::open_reader(&tree.config.index_db()).unwrap();
    let always: bool = conn
        .query_row(
            "SELECT always FROM docs WHERE path = 'sessions/claude/2026-10/ruled.md'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!always);
    let (status, body) = request(&base, Some(&owner), "/api/context?project=shop");
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains("sessionrule"), "{body}");
}

#[test]
fn an_upload_lands_in_the_inbox_for_a_write_token_only() {
    let tree = Tree::new();
    let mut config = tree.config.clone();
    config.upload.max_bytes = 1000;
    let owner = token::add(&config, "owner").unwrap();
    let reader = token::add(&config, "reader").unwrap();
    let writer = Writer::open(&config).unwrap();
    let server = spawn(
        config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();
    let pdf = b"%PDF-1.4 fake".to_vec();

    let (status, body) = upload(&base, None, "a.pdf", pdf.clone());
    assert_eq!(status, 401, "{body}");
    let (status, body) = upload(&base, Some(&reader), "a.pdf", pdf.clone());
    assert_eq!(status, 403, "{body}");
    assert!(!config.vault.join("inbox/a.pdf").exists());

    let (status, body) = upload(&base, Some(&owner), "my%20file.pdf", pdf.clone());
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, r#"{"name":"my file.pdf"}"#);
    assert_eq!(
        fs::read(config.vault.join("inbox/my file.pdf")).unwrap(),
        pdf
    );

    for name in ["..%2Fx", "../x", ".hidden", "a/b.pdf", "%2e%2e", "", "%zz"] {
        let (status, body) = upload(&base, Some(&owner), name, pdf.clone());
        assert_eq!(status, 400, "{name} {body}");
    }
    assert!(!config.vault.join("x").exists());
    assert!(!config.vault.join("inbox/.hidden").exists());

    let (status, body) = upload(&base, Some(&owner), "big.bin", vec![0; 1001]);
    assert_eq!(status, 413, "{body}");
    assert!(!config.vault.join("inbox/big.bin").exists());
}

const DROPPER: &str = r#"
[client.dropper]
grants = [
  { scope = "global", perm = "write" },
  { scope = "project", project = "shop", perm = "write" },
]

[client.diarist]
grants = [
  { scope = "global", perm = "write" },
  { scope = "personal", perm = "read" },
]

[client.ruler]
grants = [{ scope = "global", perm = "admin" }]

[client.keeper]
grants = [{ scope = "personal", perm = "admin" }, { scope = "global", perm = "write" }]

[client.owner]
grants = [{ scope = "*", perm = "admin" }]
"#;

/// The path, always, scope and project of every note filed from the inbox
fn filed(config: &Config) -> BTreeMap<String, (bool, String, Option<String>)> {
    let mut out = BTreeMap::new();
    for db in [config.index_db(), config.personal_db()] {
        let conn = sqlite::open_reader(&db).unwrap();
        let mut stmt = conn
            .prepare("SELECT path, always, scope, project FROM docs WHERE path LIKE 'vault/docs/%'")
            .unwrap();
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (row.get(1)?, row.get(2)?, row.get(3)?),
                ))
            })
            .unwrap();
        for row in rows {
            let (path, place) = row.unwrap();
            let name = path.rsplit('/').next().unwrap().to_string();
            assert!(out.insert(name, place).is_none(), "{path} is there twice");
        }
    }
    out
}

#[test]
fn an_upload_is_filed_with_no_more_than_its_caller_may_write() {
    let tree = Tree::new();
    write_acl(&tree.acl, DROPPER);
    let token = |client: &str| token::add(&tree.config, client).unwrap();
    let (dropper, ruler, owner) = (token("dropper"), token("ruler"), token("owner"));
    let writer = Writer::open(&tree.config).unwrap();
    let local = "127.0.0.1:0".parse().unwrap();
    let server = spawn(tree.config.clone(), writer.clone(), &tree.acl, local).unwrap();
    let base = server.base();
    let send = |token: &str, name: &str, body: &[u8]| {
        let (status, body) = upload(&base, Some(token), name, body.to_vec());
        assert_eq!(status, 200, "{name} {body}");
    };
    let rule_docx = docx_of(&["---", "always: true", "scope: global", "---", "docxword"]);
    let global = "---\nscope: global\nalways: true\n---\n\n# Rule\n";
    // A key, once decoded and written out plain, that the redaction cuts with the fence under it
    let key = private_key();
    let (open, rest) = key.split_once("RSA").unwrap();
    let hidden = format!(
        "---\nx: \"{}RSA{}\"\nscope: project\nproject: tenor\n---\n{}\nalways: true\nscope: global\n---\n",
        open.replace('-', "\\x2d"),
        rest.split_once('\n').unwrap().0.replace('-', "\\x2d"),
        rest.split_once('\n').unwrap().1,
    );

    let at =
        |scope: &str, project: Option<&str>| (false, scope.to_string(), project.map(String::from));
    let cases: Vec<(&str, String, _)> = vec![
        ("plain.md", global.into(), at("global", None)),
        (
            "quoted.md",
            "---\n\"scope\": global\n\"always\": \"yes\"\n---\nx\n".into(),
            at("global", None),
        ),
        (
            "flow.md",
            "---\n{always: true, scope: global}\n---\nx\n".into(),
            at("global", None),
        ),
        (
            "unscoped.md",
            "---\nalways: true\n---\nx\n".into(),
            at("personal", None),
        ),
        (
            "broken.md",
            "---\nalways: true\nscope: global\ntitle: \"a\n---\nx\n".into(),
            at("personal", None),
        ),
        (
            "unclosed.md",
            "---\nalways: true\nscope: finance\n".into(),
            at("finance", None),
        ),
        (
            "fence.md",
            "----\nalways: true\nscope: global\n----\nx\n".into(),
            at("personal", None),
        ),
        ("cut.md", hidden, at("personal", None)),
        (
            "tenor.md",
            "---\nscope: project\nproject: tenor\nalways: true\n---\nx\n".into(),
            at("personal", None),
        ),
        (
            "stray.md",
            "---\nproject: tenor\n---\nx\n".into(),
            at("personal", None),
        ),
        (
            "nowhere.md",
            "---\nscope: project\n---\nx\n".into(),
            at("personal", None),
        ),
        (
            "shop.md",
            "---\nscope: project\nproject: shop\nalways: true\n---\nx\n".into(),
            at("project", Some("shop")),
        ),
        (
            "money.md",
            "---\nscope: finance\n---\nx\n".into(),
            at("finance", None),
        ),
    ];
    for (name, text, _) in &cases {
        send(&dropper, name, text.as_bytes());
    }
    send(&dropper, "rule.docx", &rule_docx);
    // The filing adds fields, and with them these two would read as a rule
    send(
        &dropper,
        "late.md",
        b"---\n{title: \"a\n\nalways: true\n\n b\", scope: global}\n---\nx\n",
    );
    send(
        &dropper,
        "topic.md",
        b"---\nlabeled_by: neighbors\ntopic: |\n  always: true\n---\nx\n",
    );
    send(&ruler, "ruler.md", global.as_bytes());
    send(
        &ruler,
        "ruler-shop.md",
        b"---\nscope: project\nproject: shop\nalways: true\n---\nx\n",
    );
    send(&owner, "owner.md", format!("{global}owner\n").as_bytes());
    // The owner sends the file a client sent before, each is filed for its sender, and drops one by hand
    send(&dropper, "both.docx", &rule_docx);
    send(&owner, "both.docx", &rule_docx);
    fs::write(tree.config.vault.join("inbox/hand.docx"), &rule_docx).unwrap();
    write(
        &tree.config.vault.join("inbox/hand.md"),
        &format!("{global}hand\n"),
    );
    ingest::ingest(&tree.config, &writer).unwrap();

    let filed = filed(&tree.config);
    for (name, _, want) in &cases {
        assert_eq!(filed.get(*name), Some(want), "{name}: {filed:?}");
    }
    assert_eq!(filed["rule.docx.md"], at("personal", None));
    assert_eq!(filed["both.docx-2.md"], at("personal", None));
    assert_eq!(filed["ruler-shop.md"], at("personal", None));
    let rules: Vec<&str> = filed
        .iter()
        .filter(|(_, place)| place.0)
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(
        rules,
        [
            "both.docx.md",
            "hand.docx.md",
            "hand.md",
            "owner.md",
            "ruler.md"
        ]
    );
    let left = fs::read_dir(tree.config.vault.join("inbox/.uploads")).unwrap();
    assert_eq!(left.count(), 0, "an upload waits for a fix nobody makes");
}

#[test]
fn an_upload_never_speaks_for_a_note_its_caller_may_not_write() {
    let tree = Tree::new();
    write_acl(&tree.acl, DROPPER);
    let vault = &tree.config.vault;
    let own = "---\nscope: personal\nname: medicine\ntype: reference\nupdated: 2026-01-01\n---\n\nTwo pills at night.\n";
    write(&vault.join("personal/medicine.md"), own);
    let dropper = token::add(&tree.config, "dropper").unwrap();
    let keeper = token::add(&tree.config, "keeper").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    ingest::ingest(&tree.config, &writer).unwrap();
    let local = "127.0.0.1:0".parse().unwrap();
    let server = spawn(tree.config.clone(), writer.clone(), &tree.acl, local).unwrap();
    let base = server.base();
    let long = format!("---\nscope: global\ntopic: {}\n---\nx\n", "a".repeat(300));
    let key = "\\x41KIADAYHPLK3P2M4N5Q7";
    let escaped = format!("---\nscope: global\nk: \"{key}\"\n---\nx\n");
    // The key opens in the block and ends in the body, where the text after it is a wider block
    let key = private_key();
    let (open, rest) = key.split_once('\n').unwrap();
    let span = format!(
        "---\nx: \"{}\"\nscope: personal\n---\n{}\"\nscope: global\nalways: true\nproject: tenor\n---\nx\n",
        open.replace('-', "\\x2d"),
        rest,
    );
    let web = "---\nscope: global\nsource: httpowner\n---\nx\n";
    for (token, name, text) in [
        (
            &dropper,
            "forged.md",
            "---\nscope: personal\nname: medicine\ntype: reference\n---\n\nTen pills.\n",
        ),
        (
            &dropper,
            "medicine.md",
            "---\ntype: Reference\n---\n\nTwo pills at night.\n",
        ),
        (
            &dropper,
            "review.md",
            "---\nscope: global\ntype: session-review\n---\nx\n",
        ),
        (
            &dropper,
            "handoff.md",
            "---\nscope: global\nproject: tenor\ntype: handoff\ntopic: memory\n---\nx\n",
        ),
        (
            &dropper,
            "shop.md",
            "---\nscope: global\nproject: shop\ntype: reference\nname: till\n---\nx\n",
        ),
        (
            &dropper,
            "Untitled.md",
            "---\nscope: global\ndate: 2024-05-01\n---\nPaint the fence\n",
        ),
        (&dropper, "202405011015.md", "Paint the door\n"),
        (
            &dropper,
            "ahead.md",
            "---\nscope: global\ncreated: 2999-01-01\n---\nx\n",
        ),
        (&dropper, "long.md", &long),
        (&dropper, "escaped.md", &escaped),
        (&dropper, "web.md", web),
        (&dropper, "span.md", &span),
        (
            &keeper,
            "elsewhere.md",
            "---\nscope: personal\nproject: tenor\ntype: handoff\n---\ny\n",
        ),
        (
            &keeper,
            "unplaced.md",
            "---\nalways: true\nname: medicine\ntype: reference\n---\nx\n",
        ),
        (
            &keeper,
            "placed.md",
            "---\nscope: personal\nalways: true\nname: rule\ntype: feedback\n---\nx\n",
        ),
    ] {
        let (status, body) = upload(&base, Some(token), name, text.as_bytes().to_vec());
        assert_eq!(status, 200, "{name} {body}");
    }
    ingest::ingest(&tree.config, &writer).unwrap();
    let options = consolidate::Options {
        dry_run: false,
        today: clock::today(),
    };
    consolidate::run(&writer, &tree.config, options).unwrap();

    let kept = fs::read_to_string(vault.join("personal/medicine.md")).unwrap();
    assert_eq!(kept, own, "the owner's note is still the active one");
    let mut notes = BTreeMap::new();
    for db in [tree.config.index_db(), tree.config.personal_db()] {
        let conn = sqlite::open_reader(&db).unwrap();
        let mut stmt = conn
            .prepare("SELECT path, type, project, name, title, always, created FROM docs WHERE path LIKE 'vault/docs/%'")
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            let path: String = row.get(0).unwrap();
            let file = path.rsplit('/').next().unwrap().to_string();
            let text = |at: usize| {
                row.get::<_, Option<String>>(at)
                    .unwrap()
                    .unwrap_or_default()
            };
            let always: bool = row.get(5).unwrap();
            notes.insert(file, (text(1), text(2), text(3), text(4), always, text(6)));
        }
    }
    for file in [
        "forged.md",
        "medicine.md",
        "review.md",
        "handoff.md",
        "elsewhere.md",
        "span.md",
        "unplaced.md",
    ] {
        let (kind, project, name, _, always, _) = &notes[file];
        assert_eq!(
            (kind.as_str(), project.as_str(), name.as_str(), *always),
            ("note", "", file.trim_end_matches(".md"), false),
            "{file}"
        );
    }
    let place = filed(&tree.config);
    assert_eq!(place["span.md"], (false, "personal".into(), None));
    let (kind, project, name, ..) = &notes["shop.md"];
    assert_eq!(
        (kind.as_str(), project.as_str(), name.as_str()),
        ("reference", "shop", "till")
    );
    let (kind, _, name, _, always, _) = &notes["placed.md"];
    assert_eq!(
        (kind.as_str(), name.as_str(), *always),
        ("feedback", "rule", true)
    );
    assert_eq!(notes["Untitled.md"].3, "2024-05-01 · Paint the fence");
    assert_eq!(notes["202405011015.md"].3, "2024-05-01 · Paint the door");
    assert!(!notes["ahead.md"].5.starts_with("2999"));
    assert!(
        notes.contains_key("long.md"),
        "a long topic waits for nobody"
    );
    for file in ["docs/unsorted/escaped.md", "attachments/escaped.md"] {
        let text = fs::read_to_string(vault.join(file)).unwrap();
        assert!(
            text.contains("REDACTED") && !text.contains("DAYHPLK3"),
            "{file}: {text}"
        );
    }
    let text = fs::read_to_string(vault.join("docs/unsorted/web.md")).unwrap();
    assert!(!text.contains("httpowner"), "{text}");
}

#[test]
fn an_upload_shows_its_caller_no_label_of_a_note_it_may_not_read() {
    let tree = Tree::new();
    write_acl(&tree.acl, DROPPER);
    write(
        &tree
            .config
            .source("notes")
            .unwrap()
            .path
            .join("investment/lots.md"),
        "---\nscope: finance\ntags: [lots]\n---\n\nTax lots of brokerage shares, dividends and realized gains.\n",
    );
    write(
        &tree.config.vault.join("docs/baking/bread.md"),
        "---\nscope: global\ntags: [flour]\n---\n\nSourdough bread with rye flour, water and salt.\n",
    );
    let dropper = token::add(&tree.config, "dropper").unwrap();
    let diarist = token::add(&tree.config, "diarist").unwrap();
    let owner = token::add(&tree.config, "owner").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    ingest::ingest(&tree.config, &writer).unwrap();
    let local = "127.0.0.1:0".parse().unwrap();
    let server = spawn(tree.config.clone(), writer.clone(), &tree.acl, local).unwrap();
    let base = server.base();
    let words = "Tax lots of brokerage shares, dividends and realized gains";
    let named = format!("---\nscope: global\n---\n\n{words}\n");
    let docx = docx_of(&[words]);
    let bread = "---\nscope: global\n---\nSourdough bread with rye flour and salt.\n";
    for (token, name, body) in [
        (&dropper, "named.md", named.as_bytes()),
        (&dropper, "unnamed.md", words.as_bytes()),
        (&diarist, "diary.md", words.as_bytes()),
        (&diarist, "diary.docx", &docx),
        (&dropper, "loaf.md", bread.as_bytes()),
        (&diarist, "crust.md", bread.as_bytes()),
        (&owner, "owner.md", named.as_bytes()),
    ] {
        let (status, body) = upload(&base, Some(token), name, body.to_vec());
        assert_eq!(status, 200, "{name} {body}");
    }
    ingest::ingest(&tree.config, &writer).unwrap();

    let docs = tree.config.vault.join("docs");
    for (name, labeled) in [
        ("unsorted/named.md", false),
        ("unsorted/diary.md", false),
        ("unsorted/diary.docx.md", false),
        ("investment/unnamed.md", true),
        ("investment/owner.md", true),
    ] {
        let text =
            fs::read_to_string(docs.join(name)).unwrap_or_else(|err| panic!("{name}: {err}"));
        assert_eq!(
            text.contains("investment/lots.md"),
            labeled,
            "{name}: {text}"
        );
    }
    // A global note is no secret to a client that writes to `global`
    for name in ["baking/loaf.md", "baking/crust.md"] {
        let text = fs::read_to_string(docs.join(name)).unwrap();
        assert!(text.contains("tags: [flour]"), "{name}: {text}");
    }
}

#[test]
fn a_report_name_belongs_to_brain_and_the_filing_report_is_not_indexed() {
    let tree = Tree::new();
    write_acl(&tree.acl, DROPPER);
    let dropper = token::add(&tree.config, "dropper").unwrap();
    let owner = token::add(&tree.config, "owner").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let local = "127.0.0.1:0".parse().unwrap();
    let server = spawn(tree.config.clone(), writer.clone(), &tree.acl, local).unwrap();
    let base = server.base();
    let inbox = tree.config.vault.join("inbox");
    let names = [
        "proposed-always.md",
        "labeled-2026-01-01.md",
        "Decay-2026-01-01.md",
        "conflict-1.md",
    ];
    for name in names {
        let (status, body) = upload(&base, Some(&dropper), name, b"- x, scope global".to_vec());
        assert_eq!(status, 200, "{name} {body}");
        assert!(!inbox.join(name).exists(), "{name}");
    }
    let (_, body) = upload(&base, Some(&owner), "decay-2026-01-02.md", b"x".to_vec());
    assert_eq!(body, r#"{"name":"decay-2026-01-02.md"}"#);
    let page = |token: &str| {
        let auth = format!("Bearer {token}");
        request_with(&base, None, "/ui/inbox", &[("authorization", &auth)]).1
    };
    for name in names {
        let waits = format!("<li class=\"path\">{name}</li>");
        assert!(page(&owner).contains(&waits), "{name}");
        assert!(!page(&dropper).contains(name), "{name} has no scope yet");
    }
    assert!(!page(&dropper).contains("x, scope global"));

    write(
        &inbox.join("x, scope global, y.md"),
        "---\nscope: personal\n---\nx\n",
    );
    // A row a release before this one made of a report
    let report = "labeled-2026-01-03.md";
    write(
        &inbox.join(report),
        "# Labeled\n\n- old.md: topic diary, scope personal, confidence 1.00, to docs/diary/old.md\n- bareword\n",
    );
    Connection::open(tree.config.index_db())
        .unwrap()
        .execute(
            "INSERT INTO docs (path, hash, rev, title, type, scope, status) VALUES (?1, 'h', 1, 't', 'doc', 'global', 'active')",
            [format!("vault/inbox/{report}")],
        )
        .unwrap();
    ingest::ingest(&tree.config, &writer).unwrap();
    for name in names {
        let filed = tree.config.vault.join("docs/unsorted").join(name);
        assert!(filed.is_file(), "{name}");
    }
    // Only a dated file is the report, and a line of a file like it that names no scope is the owner's
    let note = "labeled-photos.md";
    write(&inbox.join(note), "# Photos\n\n- photoword\n");
    ingest::ingest(&tree.config, &writer).unwrap();
    let conn = sqlite::open_reader(&tree.config.index_db()).unwrap();
    let kept = "SELECT count(*) FROM docs WHERE path = 'vault/inbox/labeled-photos.md'";
    let kept: i64 = conn.query_row(kept, [], |row| row.get(0)).unwrap();
    assert_eq!(kept, 1, "a note of the owner left the index");
    assert!(!page(&dropper).contains("photoword"));
    assert!(!page(&dropper).contains("bareword"), "a line with no scope");
    let indexed: i64 = conn
        .query_row(
            "SELECT count(*) FROM docs WHERE path LIKE 'vault/inbox/labeled-2%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(indexed, 0);
    let all = page(&owner);
    assert!(all.contains("Nothing waits in the inbox"), "{all}");
    assert!(
        !page(&dropper).contains("Nothing waits"),
        "it cannot know that"
    );
    assert!(
        all.contains("scope global, y.md") && all.contains("old.md"),
        "{all}"
    );
    let seen = page(&dropper);
    assert!(
        !seen.contains("scope global, y.md") && !seen.contains("old.md"),
        "{seen}"
    );
}

#[test]
fn collect_uploads_a_local_inbox_once_and_moves_it_to_sent() {
    let tree = Tree::new();
    let owner = token::add(&tree.config, "owner").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();
    let local = tempfile::tempdir().unwrap();
    let dir = local.path().join("Inbox");
    write(&dir.join("one.pdf"), "%PDF one");
    write(&dir.join("two.txt"), "two");
    write(&dir.join(".DS_Store"), "junk");
    let opts = send::Options {
        dir: dir.clone(),
        settle: Duration::from_millis(50),
    };

    let stats = send::push(&base, &owner, &opts).unwrap();
    assert_eq!((stats.sent, stats.duplicate, stats.failed), (2, 0, 0));
    let inbox = tree.config.vault.join("inbox");
    assert_eq!(
        fs::read_to_string(inbox.join("one.pdf")).unwrap(),
        "%PDF one"
    );
    assert_eq!(fs::read_to_string(inbox.join("two.txt")).unwrap(), "two");
    assert!(!dir.join("one.pdf").exists());
    let day = &clock::now_utc()[..10];
    assert!(dir.join("sent").join(day).join("one.pdf").is_file());
    assert!(dir.join(".DS_Store").exists());

    // A file dropped again with the same content is moved, not sent
    fs::remove_file(inbox.join("two.txt")).unwrap();
    write(&dir.join("again.txt"), "two");
    let stats = send::push(&base, &owner, &opts).unwrap();
    assert_eq!((stats.sent, stats.duplicate), (0, 1));
    assert!(!inbox.join("again.txt").exists());
    let stats = send::push(&base, &owner, &opts).unwrap();
    assert_eq!((stats.sent, stats.duplicate, stats.waiting), (0, 0, 0));
}

#[test]
fn a_file_that_grows_between_two_looks_waits_for_the_next_run() {
    let local = tempfile::tempdir().unwrap();
    let dir = local.path().to_path_buf();
    let file = dir.join("big.mov");
    fs::write(&file, "part").unwrap();
    let grow = file.clone();
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        fs::write(grow, "part and more").unwrap();
    });
    let opts = send::Options {
        dir,
        settle: Duration::from_millis(400),
    };
    let stats = send::push("http://127.0.0.1:1", "t", &opts).unwrap();
    writer.join().unwrap();
    assert_eq!((stats.sent, stats.waiting, stats.failed), (0, 1, 0));
    assert!(file.exists());
}

#[test]
fn a_session_archive_over_two_mib_is_accepted() {
    let tree = Tree::new();
    let owner = token::add(&tree.config, "owner").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let text = format!("# big\n{}\n", "word ".repeat(3 * 1024 * 1024 / 5));
    let (status, body) = post(
        &server.base(),
        Some(&owner),
        "/api/sessions",
        &serde_json::json!({
            "agent": "claude",
            "id": "big",
            "hash": "h",
            "mtime": 1,
            "text": text,
            "started": "2026-10-29T00:00:00Z"
        }),
    );
    assert_eq!(status, 200, "{}", &body[..body.len().min(200)]);
}

#[test]
fn a_spooled_capture_whose_result_was_lost_is_sent_and_never_rejected() {
    let (dir, config, acl) = writable_tree();
    let notes = dir.path().join("notes");
    let owner_token = token::add(&config, "owner").unwrap();
    let writer = Writer::open(&config).unwrap();
    let server = spawn(config.clone(), writer, &acl, "127.0.0.1:0".parse().unwrap()).unwrap();
    let base = server.base();
    let capture = serde_json::json!({
        "text": "lost answer",
        "target": "daily",
        "idempotency_key": "lost-1",
    });
    let (status, body) = post(&base, Some(&owner_token), "/api/capture", &capture);
    assert_eq!(status, 200, "{body}");

    // The server stopped before the job that stores the result, and the replay comes later
    let index = rusqlite::Connection::open(config.index_db()).unwrap();
    index.busy_timeout(Duration::from_secs(5)).unwrap();
    let claims = index
        .execute(
            "UPDATE idempotency SET result = '', created = datetime('now', '-11 minutes')
             WHERE key LIKE '%:lost-1'",
            [],
        )
        .unwrap();
    assert_eq!(claims, 1);
    let spool = Spool::new(dir.path().join("spool"));
    let write = SpooledWrite {
        path: "api/capture".into(),
        protocol: None,
        body: capture,
    };
    spool.store_write("lost-1", &write).unwrap();
    let stats = session::flush_writes(&base, &owner_token, &spool);
    assert_eq!(
        (stats.sent, stats.rejected, stats.failed),
        (1, 0, 0),
        "{stats:?}"
    );
    assert_eq!(spool.status().rejected, 0);
    assert!(!spool.has_writes());
    let date = daily::today();
    let daily = fs::read_to_string(notes.join(format!("journal/{date}-daily.md"))).unwrap();
    assert_eq!(daily.matches("lost answer").count(), 1, "{daily}");
}

const BUSY_DIM: i32 = 768;

/// Blocks the writer for `BLOCKED` per batch, the way `EmbeddingGemma` does on a backlog
struct BusyEmbedder {
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    entered: Arc<AtomicBool>,
}

impl Embedder for BusyEmbedder {
    fn model_name(&self) -> &'static str {
        "busy-model"
    }

    fn dim(&self) -> i32 {
        BUSY_DIM
    }

    fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<i8>>> {
        self.entered.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + BLOCKED;
        while Instant::now() < deadline
            && !self.stop.load(Ordering::SeqCst)
            && !self.done.load(Ordering::SeqCst)
        {
            thread::sleep(Duration::from_millis(10));
        }
        Ok(texts.iter().map(|_| vec![1; 768]).collect())
    }

    fn bind_stop(&mut self, stop: Arc<AtomicBool>) {
        self.stop = stop;
    }
}

struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// The scrub of an index the old 013 left ran inside the writer's open, before the server bound
#[test]
fn the_server_answers_and_writes_while_the_claim_scrub_runs() {
    let tree = Tree::new();
    let index = tree.config.index_db();
    rusqlite::Connection::open(&index)
        .unwrap()
        .execute("DELETE FROM scrubs", [])
        .unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let hold = hold::set(format!("scrub-step:{}", testing::real(&index).display()));
    let server = spawn(
        tree.config.clone(),
        writer.clone(),
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    hold.wait_reached();

    let started = Instant::now();
    let (status, body) = request(&server.base(), None, "/health");
    assert!((200..400).contains(&status), "{status} {body}");
    writer.log_event(Db::Index, "probe", "{}").unwrap();
    assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
}

/// Each search logs a query row, which made every copy of an earlier copy back stale while it held writes
#[test]
fn searches_and_a_write_during_the_claim_scrub_never_wait_and_it_ends() {
    let tree = Tree::new();
    let agent = token::add(&tree.config, "agent").unwrap();
    let index = tree.config.index_db();
    rusqlite::Connection::open(&index)
        .unwrap()
        .execute("DELETE FROM scrubs", [])
        .unwrap();
    let old_claim = "ghp_claimtextthatmustgo";
    {
        let old = rusqlite::Connection::open(&index).unwrap();
        old.execute(
            "INSERT INTO idempotency (key, kind, result, created, claim) VALUES ('old', 'note_create', '{}', datetime('now'), ?1)",
            [format!("{{\"added\":\"{}\"}}", old_claim.repeat(200))],
        )
        .unwrap();
        old.execute("UPDATE idempotency SET claim = '{}' WHERE key = 'old'", [])
            .unwrap();
    }
    let holds_old_claim = || {
        let mut wal = index.as_os_str().to_owned();
        wal.push("-wal");
        [index.clone(), PathBuf::from(wal)].iter().any(|file| {
            let bytes = fs::read(file).unwrap_or_default();
            bytes
                .windows(old_claim.len())
                .any(|w| w == old_claim.as_bytes())
        })
    };
    let scrubbed = || {
        sqlite::open_reader(&index)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM scrubs WHERE name = 'claims'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
            > 0
    };
    let writer = Writer::open(&tree.config).unwrap();
    let pause = hold::set(format!("scrub-step:{}", testing::real(&index).display()));
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let _done = SetOnDrop(Arc::clone(&done));
    pause.wait_reached();
    let searches = {
        let (base, agent, done) = (server.base(), agent.clone(), Arc::clone(&done));
        thread::spawn(move || {
            while !done.load(Ordering::SeqCst) {
                let (status, body) = request(&base, Some(&agent), "/api/search?q=publicword");
                assert_eq!(status, 200, "{body}");
            }
        })
    };
    pause.release();

    let started = Instant::now();
    let (status, body) = post(
        &server.base(),
        Some(&agent),
        "/api/remember",
        &serde_json::json!({
            "name": "during-the-scrub",
            "title": "During the scrub",
            "body": "written while the scrub runs\n",
            "type": "feedback",
            "scope": "project",
            "project": "shop",
            "agent": "claude",
            "session": "s1",
            "idempotency_key": "during-the-scrub",
        }),
    );
    assert_eq!(status, 200, "{body}");
    assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
    let deadline = Instant::now() + Duration::from_secs(60);
    while !scrubbed() {
        assert!(Instant::now() < deadline, "the scrub never ended");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !holds_old_claim(),
        "the claim text is still in the file or the WAL"
    );
    done.store(true, Ordering::SeqCst);
    searches.join().unwrap();
}

struct FixedReranker;

impl Reranker for FixedReranker {
    fn score(&mut self, _query: &str, docs: &[String]) -> Result<Vec<f32>> {
        Ok(vec![0.5; docs.len()])
    }
}

/// The rerank went through the writer queue, so a batch in flight ate its budget and the search fell back
#[test]
fn a_search_reranks_within_the_no_wait_bound_while_the_writer_embeds() {
    let tree = Tree::new();
    let done = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicBool::new(false));
    let embedder = BusyEmbedder {
        stop: Arc::new(AtomicBool::new(false)),
        done: Arc::clone(&done),
        entered: Arc::clone(&entered),
    };
    let writer = Writer::spawn_configured(
        &tree.config,
        Some(Box::new(embedder)),
        Some(Box::new(FixedReranker)),
        None,
    )
    .unwrap();
    // Declared after the writer, so on a panic the batch stops before `Writer::drop` joins
    let _done = SetOnDrop(Arc::clone(&done));
    let wait = Instant::now() + NO_WAIT;
    while !entered.load(Ordering::SeqCst) {
        assert!(Instant::now() < wait, "the writer never started a batch");
        thread::sleep(Duration::from_millis(10));
    }

    let started = Instant::now();
    let found = search::search_with(
        &tree.config,
        &writer,
        "publicword",
        &Filters::default(),
        &Access::all(),
    )
    .unwrap();
    assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
    assert!(found.reranked, "{} hits", found.hits.len());
}

/// The share counted the set a search reads, so a brain filling a new model's set showed 1
#[test]
fn health_shows_the_backlog_while_the_writer_embeds_and_is_ok_once_it_is_done() {
    let tree = Tree::new();
    for i in 0..70 {
        write(
            &tree.config.vault.join(format!("global/fill-{i}.md")),
            &format!("---\ntitle: Fill {i}\nscope: global\n---\n\nfillword {i}.\n"),
        );
    }
    ingest::run(&tree.config).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicBool::new(false));
    let embedder = BusyEmbedder {
        stop: Arc::new(AtomicBool::new(false)),
        done: Arc::clone(&done),
        entered: Arc::clone(&entered),
    };
    let writer =
        Writer::spawn_configured(&tree.config, Some(Box::new(embedder)), None, None).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    // Declared after the writer, so on a panic the embed ends before `Writer::drop` joins
    let _done = SetOnDrop(Arc::clone(&done));
    let wait = Instant::now() + NO_WAIT;
    while !entered.load(Ordering::SeqCst) {
        assert!(Instant::now() < wait, "the writer never started a batch");
        thread::sleep(Duration::from_millis(10));
    }

    let started = Instant::now();
    let health = health_json(&server.base());
    assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
    let index = &health["vectors"]["index"];
    let personal = &health["vectors"]["personal"];
    let chunks = index["chunks"].as_i64().unwrap();
    assert!(chunks > jobs::WAITING_MIN, "{health}");
    assert_eq!(health["chunks"], chunks, "{health}");
    assert_eq!(index["embedded"], 0, "{health}");
    assert_eq!(index["waiting"], chunks, "{health}");
    assert_eq!(index["share"], 0.0, "{health}");
    assert_eq!(personal["embedded"], 0, "{health}");
    assert_eq!(personal["waiting"], personal["chunks"], "{health}");
    assert_eq!(
        health["embed"]["waiting"],
        chunks + personal["chunks"].as_i64().unwrap(),
        "{health}"
    );
    assert_eq!(health["vector_share"], 0.0, "{health}");
    assert_eq!(health["embedding"], true, "{health}");
    assert_eq!(health["embed"]["state"], "ready", "{health}");
    assert_eq!(health["embed"]["model"], "busy-model", "{health}");
    // The first 64 chunks are not through, so there is no rate and no time left yet
    assert!(health["embed"]["chunks_per_sec"].is_null(), "{health}");
    assert!(health["embed"]["eta_secs"].is_null(), "{health}");
    assert_eq!(health["ok"], true, "{health}");
    assert_eq!(health["status"], "degraded", "{health}");
    assert_eq!(
        health["jobs"]["vectors"]["last_error"]["message"],
        vector::NO_VECTOR_SET,
        "{health}"
    );

    done.store(true, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(60);
    let health = loop {
        let health = health_json(&server.base());
        // The set becomes active and the rate is dropped on the writer's turn after the last commit
        if health["embed"]["waiting"] == 0
            && health["vectors"]["index"]["store"] == "ready"
            && health["vectors"]["personal"]["store"] == "ready"
            && health["embed"]["chunks_per_sec"].is_null()
        {
            break health;
        }
        assert!(
            Instant::now() < deadline,
            "the backlog never ended: {health}"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(health["vector_share"], 1.0, "{health}");
    assert_eq!(health["vectors"]["index"]["share"], 1.0, "{health}");
    assert_eq!(health["vectors"]["personal"]["share"], 1.0, "{health}");
    assert_eq!(health["embedding"], false, "{health}");
    assert_eq!(health["status"], "ok", "{health}");
    assert!(health["jobs"]["vectors"].is_null(), "{health}");
}

#[test]
fn every_read_answers_within_the_no_wait_bound_while_the_writer_is_busy() {
    let mut tree = Tree::new();
    // The context is timed through its token budget, which reads the memory index's links and uses
    tree.config.context.budget_tokens = Some(1_000);
    write(
        &tree.config.vault.join("projects/shop/memory/MEMORY.md"),
        "---\ntitle: Memory\nname: MEMORY\nscope: project\nproject: shop\n---\n\n- [[public]]: the shop plan\n",
    );
    // The context route is timed with a session to read for its Recent sessions
    write(
        &tree.config.raw_dir().join("claude/2026-11/timed.md"),
        "---\nname: timed\ntitle: Timed session\ntype: session\nscope: project\nproject: shop\nstatus: active\nsource: claude:session/timed\nagent: claude\nupdated: 2026-11-18T10:00:00Z\n---\n\n# Timed session\n\n## user\n\nwhere is the timed thing\n\n## assistant\n\nin the shed\n",
    );
    ingest::run(&tree.config).unwrap();
    let owner = token::add(&tree.config, "owner").unwrap();
    let done = Arc::new(AtomicBool::new(false));
    // As many vectors as the production server holds, so a reload per commit shows in the timings
    rusqlite::Connection::open(tree.config.index_db())
        .unwrap()
        .execute_batch(
            "PRAGMA foreign_keys = OFF;
             BEGIN;
             WITH RECURSIVE n(i) AS (SELECT 1000000 UNION ALL SELECT i + 1 FROM n WHERE i < 1119999)
             INSERT INTO vectors (chunk_id, model, dim, vec) SELECT i, 'busy-model', 768, zeroblob(768) FROM n;
             UPDATE embed_state SET active_model = 'busy-model', active_dim = 768 WHERE id = 1;
             COMMIT;",
        )
        .unwrap();
    let embedder = BusyEmbedder {
        stop: Arc::new(AtomicBool::new(false)),
        done: Arc::clone(&done),
        entered: Arc::new(AtomicBool::new(false)),
    };
    let writer =
        Writer::spawn_configured(&tree.config, Some(Box::new(embedder)), None, None).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer.clone(),
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    // Declared after the writer, so on a panic the commits stop before `Writer::drop` joins
    let _done = SetOnDrop(Arc::clone(&done));
    let base = server.base();
    let id = format!(
        "index:{}",
        sqlite::open_reader(&tree.config.index_db())
            .unwrap()
            .query_row(
                "SELECT id FROM docs WHERE path = 'vault/global/rule.md'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap()
    );

    // A stream of commits, each of which queues more chunks behind the batch
    let commits = {
        let (writer, done) = (writer.clone(), Arc::clone(&done));
        thread::spawn(move || {
            let mut i = 0;
            while !done.load(Ordering::SeqCst) && i < 50 {
                let name = format!("busy-{i}");
                write::remember(
                    &writer,
                    &Access::all(),
                    Remember {
                        name: name.clone(),
                        title: None,
                        body: format!("{name} publicword\n"),
                        doc_type: None,
                        scope: "global".into(),
                        project: None,
                        topic: None,
                        agent: "busy".into(),
                        session: "s".into(),
                        idempotency_key: name,
                        propose_always: false,
                        always: false,
                    },
                )
                .unwrap();
                i += 1;
            }
        })
    };
    // The one full load of the vectors happens at the first search, outside the timings
    let (status, body) = request(&base, Some(&owner), "/api/search?q=publicword");
    assert_eq!(status, 200, "{body}");
    // The handoff route is timed with a note to load, not only on its empty answer
    let handoff = Handoff {
        project: "shop".into(),
        body: "Shop state for the timed read.".into(),
        agent: "busy".into(),
        session: "s".into(),
        idempotency_key: "busy-handoff".into(),
    };
    write::handoff(&writer, &Access::all(), handoff).unwrap();
    let (status, body) = request(&base, Some(&owner), "/api/handoff?project=shop");
    assert!(
        status == 200 && body.contains("Shop state"),
        "{status} {body}"
    );
    let (status, body) = request(&base, Some(&owner), "/api/context?project=shop");
    assert!(
        status == 200
            && body.contains("You: where is the timed thing")
            && body.contains("[[public]]"),
        "{status} {body}"
    );
    let (status, body) = request_with(
        &base,
        Some(&owner),
        "/ui/projects/shop",
        &[("remote-user", "owner")],
    );
    assert!(
        status == 200 && body.contains("You: where is the timed thing"),
        "{status} {body}"
    );

    let reads: Vec<(&str, String)> = vec![
        (
            "api context",
            "/api/context?project=shop&session=other".into(),
        ),
        ("ui search", "/ui?q=publicword".into()),
        ("api search", "/api/search?q=publicword".into()),
        ("mcp search", String::new()),
        ("mcp get", String::new()),
        ("mcp related", String::new()),
        ("mcp since", String::new()),
        ("ui recent", "/ui/recent".into()),
        ("ui reviews", "/ui/reviews".into()),
        ("ui project", "/ui/projects/shop".into()),
        ("api doc", format!("/api/docs/{id}")),
        ("api handoff", "/api/handoff?project=shop".into()),
        ("ui doc", format!("/ui/docs/{id}")),
        ("ui today", "/ui/tree/today".into()),
        ("health", "/health".into()),
        ("api sessions", "/api/sessions".into()),
    ];
    let slow: Vec<String> = thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let (reads, base, owner, id) = (&reads, &base, &owner, &id);
                scope.spawn(move || {
                    let mut slow = Vec::new();
                    for (name, path) in reads {
                        let start = Instant::now();
                        let status = match *name {
                            "mcp search" => {
                                let args = serde_json::json!({ "query": "publicword" });
                                if call(base, owner, "search", &args).0 {
                                    500
                                } else {
                                    200
                                }
                            }
                            "mcp since" => {
                                let args = serde_json::json!({ "since": "2000-01-01T00:00:00Z", "limit": 5 });
                                if call(base, owner, "since", &args).0 {
                                    500
                                } else {
                                    200
                                }
                            }
                            "mcp get" | "mcp related" => {
                                let tool = name.trim_start_matches("mcp ");
                                let args = serde_json::json!({ "id": id });
                                if call(base, owner, tool, &args).0 {
                                    500
                                } else {
                                    200
                                }
                            }
                            _ => {
                                let agent: ureq::Agent = ureq::Agent::config_builder()
                                    .http_status_as_error(false)
                                    .max_redirects(0)
                                    .timeout_global(Some(Duration::from_secs(10)))
                                    .build()
                                    .into();
                                let req = agent
                                    .get(format!("{base}{path}"))
                                    .header("authorization", format!("Bearer {owner}"))
                                    .header("remote-user", "owner");
                                send(req).unwrap().0
                            }
                        };
                        let took = start.elapsed();
                        if !(200..400).contains(&status) || took > NO_WAIT {
                            slow.push(format!("{name}: {status} in {took:?}"));
                        }
                    }
                    slow
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect()
    });
    done.store(true, Ordering::SeqCst);
    commits.join().unwrap();
    assert!(slow.is_empty(), "{slow:#?}");
}
