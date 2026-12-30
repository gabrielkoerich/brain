use std::fs;
use std::time::Duration;

use super::{Tree, call, post, post_with, request, request_with, writable_tree, write, write_acl};
use crate::config::Config;
use crate::serve::http::remote::http_agent;
use crate::serve::http::spawn;
use crate::store::acl::Access;
use crate::store::db::Writer;
use crate::store::sqlite::Db;
use crate::text::props::PropType;
use crate::vault::write::Remember;
use crate::{
    clock, eval,
    serve::{token, ui},
    store::{catalog, sqlite},
    text::title,
    upkeep::ingest,
    vault::{daily, edit, write},
};

fn data_hash(page: &str) -> String {
    let rest = page
        .split("data-hash=\"")
        .nth(1)
        .unwrap_or_else(|| panic!("{page}"));
    rest.split('"').next().unwrap().to_string()
}

fn doc_ref(config: &Config, db: Db, path: &str) -> String {
    let file = match db {
        Db::Index => config.index_db(),
        Db::Personal => config.personal_db(),
    };
    let id: i64 = sqlite::open_reader(&file)
        .unwrap()
        .query_row("SELECT id FROM docs WHERE path = ?", [path], |row| {
            row.get(0)
        })
        .unwrap();
    format!("{}:{id}", db.as_str())
}

fn ui_upload(base: &str, user: &str, name: &str, body: Vec<u8>) -> (u16, String) {
    let mut response = http_agent()
        .post(format!("{base}/ui/inbox"))
        .header("x-filename", name)
        .header("remote-user", user)
        .send(body)
        .unwrap();
    let status = response.status().as_u16();
    (status, response.body_mut().read_to_string().unwrap())
}

fn ui_paths(body: &str) -> Vec<String> {
    let list = body.split("<div class=\"results\">").nth(1).unwrap_or("");
    let list = list.split("</main>").next().unwrap_or("");
    let mut paths: Vec<_> = list
        .split("<div class=\"path\">")
        .skip(1)
        .filter_map(|rest| rest.split('<').next())
        .map(str::to_string)
        .collect();
    paths.sort();
    paths
}

#[test]
fn relative_links_in_a_memory_index_lead_to_their_notes_on_the_project_and_note_pages() {
    let tree = Tree::new();
    let vault = &tree.config.vault;
    write(
        &vault.join("projects/storefront/memory/MEMORY.md"),
        "- [Code style](project_code_style.md) — how the code is laid out\n\
- [api <b>token</b>](reference_api_token.md) — where it is kept\n\
- [Release checklist](release-checklist.md) — before each tag\n\
- [Docs site](https://example.com/docs) — the manual\n\
- [Climbs out](../../../../vault/projects/storefront/memory/project_code_style.md) — outside\n",
    );
    write(
        &vault.join("projects/storefront/memory/project_code_style.md"),
        "---\nname: project_code_style\ndescription: style\ntype: project\n---\n\nTwo spaces, no tabs.\n",
    );
    write(
        &vault.join("projects/storefront/memory/reference_api_token.md"),
        "---\nname: reference_api_token\ndescription: token place\ntype: reference\n---\n\nThe token lives in the secret store.\n",
    );
    ingest::run(&tree.config).unwrap();
    let conn = sqlite::open_reader(&tree.config.index_db()).unwrap();
    let id = |name: &str| -> String {
        let id: i64 = conn
            .query_row(
                "SELECT id FROM docs WHERE path = ?",
                [format!("vault/projects/storefront/memory/{name}")],
                |row| row.get(0),
            )
            .unwrap();
        format!("index:{id}")
    };
    let (style, key, index) = (
        id("project_code_style.md"),
        id("reference_api_token.md"),
        id("MEMORY.md"),
    );
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();
    let owner = [("remote-user", "owner")];

    let check = |body: &str| {
        for want in [
            format!("<a href=\"/ui/docs/{style}\">Code style</a>"),
            format!("<a href=\"/ui/docs/{key}\">api &lt;b&gt;token&lt;/b&gt;</a>"),
            "<a class=\"broken\" title=\"Broken link: no note you can read matches release-checklist.md\">Release checklist</a>".into(),
            "<a class=\"ext\" href=\"https://example.com/docs\" rel=\"noopener noreferrer\">Docs site</a>".into(),
            "<a class=\"broken\" title=\"Broken link: no note you can read matches ../../../../vault/projects/storefront/memory/project_code_style.md\">Climbs out</a>".into(),
        ] {
            assert!(body.contains(&want), "{want}: {body}");
        }
        assert!(!body.contains("<b>token</b>"), "{body}");
        assert!(!body.contains("]("), "{body}");
    };
    let (status, body) = request_with(&base, None, "/ui/projects/storefront", &owner);
    assert_eq!(status, 200, "{body}");
    check(&body);
    let (status, body) = request_with(&base, None, &format!("/ui/docs/{index}"), &owner);
    assert_eq!(status, 200, "{body}");
    check(&body);
}

/// The diary lists the reviews of the caller's projects, each under its day with its session link
fn assert_reviews(base: &str, agent: &str, owner: &[(&str, &str)]) {
    let (status, body) = request_with(base, None, "/ui/reviews", owner);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("No session reviews."), "{body}");
    for (project, session, went) in [
        ("shop", "sess-ui", "shopreview <b>went</b> wrong"),
        ("tenor", "t1", "tenorreview"),
    ] {
        let (failed, text) = call(
            base,
            agent,
            "session_review",
            &serde_json::json!({
                "project": project, "session": session, "agent": "claude", "model": "m", "went": went
            }),
        );
        // This token writes to shop only
        assert_eq!(failed, project != "shop", "{text}");
    }

    let (_, body) = request_with(base, None, "/ui/reviews", owner);
    let day = clock::today_date();
    for want in [
        format!("<h2>{day}</h2>"),
        format!("Session review {day}, shop"),
        "shopreview".into(),
        "claude, <code>m</code>".into(),
        "/ui/docs/index:".into(),
    ] {
        assert!(body.contains(&want), "{want}: {body}");
    }
    assert!(!body.contains("<b>went</b>"), "{body}");
    assert!(!body.contains("tenorreview"), "{body}");
    let (_, body) = request_with(base, None, "/ui/reviews?project=tenor", owner);
    assert!(body.contains("No session reviews."), "{body}");
    let (_, body) = request_with(base, None, "/ui/reviews?project=shop&skip=1", owner);
    assert!(body.contains("No session reviews."), "{body}");
    let (_, body) = request_with(base, None, "/ui?q=shopreview&type=session-review", owner);
    assert!(
        ui_paths(&body)[0].ends_with("reviews/claude.sess-ui.md"),
        "{body}"
    );
}

#[test]
fn the_ui_filters_search_shows_a_project_recent_changes_a_session_and_takes_an_upload() {
    let tree = Tree::new();
    let vault = &tree.config.vault;
    write(
        &vault.join("projects/shop/rules.md"),
        "---\ntitle: Shop rule\ntype: feedback\nscope: project\nproject: shop\nalways: true\n---\n\nrunrule before each commit.\n",
    );
    write(
        &vault.join("projects/shop/memory/index.md"),
        "---\nname: memory\ntitle: Shop memory\nscope: project\nproject: shop\n---\n\n- [[cache-note]] where the cache lives\n",
    );
    write(
        &vault.join("projects/shop/memory/cache-note.md"),
        "---\nname: cache-note\ntitle: Cache note\nscope: project\nproject: shop\n---\n\nThe cache lives in data.\n",
    );
    write(
        &vault.join("projects/shop/learnings/gotchas/README.md"),
        "---\nname: shop-gotchas\ntitle: gotchas\ntype: learning\nscope: project\nproject: shop\n---\n\n- 2026-10-01: compiledword needs WAL\n",
    );
    write(
        &vault.join("projects/shop/learnings/gotchas/entries.md"),
        "---\nname: shop-gotchas-entries\ntitle: gotchas entries\ntype: learning-entry\nscope: project\nproject: shop\n---\n\n## 2026-10-01 aaaa1111\n\ncompiledword needs WAL\n\nSources: [[sess-ui]]\n",
    );
    write(
        &vault.join("projects/shop/handoff.md"),
        "---\ntitle: Shop handoff\ntype: handoff\nscope: project\nproject: shop\n---\n\nhandoffword: finish the cache.\n",
    );
    write(
        &tree.config.raw_dir().join("claude/2026-10/sess-ui.md"),
        "---\nname: sess-ui\ntitle: Fix the cache\ntype: session\nscope: project\nproject: shop\nstatus: active\nsource: claude:session/sess-ui\nagent: claude\n---\n\n# Fix the cache\n\nmodel: opus\n\n## user\n\nwhy is publicword slow\n\n## assistant\n\nthe cache is cold\n\n### tool: bash\n\n```\nrg cache\n## user\n```\n",
    );
    ingest::run(&tree.config).unwrap();
    let agent = token::add(&tree.config, "agent").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();
    let owner = [("remote-user", "owner")];

    let (status, body) = request_with(&base, None, "/ui", &owner);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("<select name=\"project\""), "{body}");
    assert!(body.contains("<option value=\"tenor\">"), "{body}");
    assert!(body.contains("<option value=\"sessions\">"), "{body}");
    assert!(body.contains("/ui/projects"), "{body}");
    assert!(body.contains("/ui/recent"), "{body}");
    assert!(body.contains("/ui/inbox"), "{body}");
    let (_, body) = request(&base, Some(&agent), "/ui");
    assert!(!body.contains("value=\"personal\""), "{body}");

    let (status, body) = request_with(&base, None, "/ui?q=publicword&project=shop", &owner);
    assert_eq!(status, 200, "{body}");
    assert!(
        ui_paths(&body).contains(&"sessions/claude/2026-10/sess-ui.md".to_string()),
        "{body}"
    );
    let (status, body) = request_with(
        &base,
        None,
        "/ui?q=publicword&project=shop&source=vault&type=&scope=",
        &owner,
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(ui_paths(&body), vec!["vault/projects/shop/public.md"]);
    assert!(body.contains("<option value=\"shop\" selected>"), "{body}");
    assert!(body.contains("<option value=\"vault\" selected>"), "{body}");
    assert!(body.contains("/ui/projects/shop"), "{body}");

    assert_reviews(&base, &agent, &owner);

    let (status, body) = request_with(&base, None, "/ui/projects", &owner);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("/ui/projects/shop"), "{body}");
    assert!(body.contains("/ui/projects/tenor"), "{body}");

    let (status, body) = request_with(&base, None, "/ui/projects/shop", &owner);
    assert_eq!(status, 200, "{body}");
    for want in [
        "Shop rule",
        "runrule before each commit",
        "Shop memory",
        "where the cache lives",
        "Cache note",
        "gotchas",
        "compiledword needs WAL",
        ">entries</a>",
        "learning · gotchas",
        "Shop handoff",
        "handoffword",
        "/ui/recent?project=shop",
    ] {
        assert!(body.contains(want), "{want}: {body}");
    }
    assert!(!body.contains("Tenor plan"), "{body}");
    let (status, body) = request_with(
        &base,
        None,
        "/ui/projects/shop",
        &[("remote-user", "reader")],
    );
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains("Shop rule"), "{body}");
    assert!(!body.contains("handoffword"), "{body}");
    let (status, _) = request_with(&base, None, "/ui/projects/..bad", &owner);
    assert_eq!(status, 400);

    let (status, body) = request_with(&base, None, "/ui?q=cold&source=sessions", &owner);
    assert_eq!(status, 200, "{body}");
    let at = body
        .find(">Fix the cache</a>")
        .unwrap_or_else(|| panic!("{body}"));
    let id = body[..at]
        .rsplit_once("/ui/docs/")
        .and_then(|(_, rest)| rest.split('"').next())
        .unwrap_or_else(|| panic!("{body}"))
        .to_string();
    let (status, body) = request_with(&base, None, &format!("/ui/docs/{id}"), &owner);
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("<div class=\"turn user\" id=\"turn-1\">"),
        "{body}"
    );
    assert!(body.contains("<div class=\"turn assistant\">"), "{body}");
    assert!(
        body.contains("<summary>tool: bash · rg cache… · 2 lines</summary>"),
        "{body}"
    );
    assert_eq!(
        body.matches("<div class=\"turn user\"").count(),
        1,
        "{body}"
    );
    assert!(body.contains("Distilled notes"), "{body}");
    assert!(body.contains("gotchas entries"), "{body}");

    for name in ["first", "second"] {
        let (status, body) = post(
            &base,
            Some(&agent),
            "/api/remember",
            &serde_json::json!({
                "name": format!("recent-{name}"),
                "title": format!("Recent {name}"),
                "body": "fresh note\n",
                "type": "feedback",
                "scope": "project",
                "project": "shop",
                "agent": "claude",
                "session": "s1",
                "idempotency_key": format!("recent-{name}"),
            }),
        );
        assert_eq!(status, 200, "{body}");
    }
    let (status, body) = request_with(&base, None, "/ui/recent?project=shop", &owner);
    assert_eq!(status, 200, "{body}");
    let second = body
        .find("Recent second")
        .unwrap_or_else(|| panic!("{body}"));
    let first = body
        .find("Recent first")
        .unwrap_or_else(|| panic!("{body}"));
    assert!(second < first, "{body}");
    assert!(body.contains("<option value=\"shop\" selected>"), "{body}");
    let (_, body) = request_with(&base, None, "/ui/recent?project=tenor", &owner);
    assert!(!body.contains("Recent second"), "{body}");
    assert!(body.contains("No changes."), "{body}");
    let (_, body) = request_with(&base, None, "/ui/projects/shop", &owner);
    assert!(body.contains("Recent second"), "{body}");

    let (status, body) = request_with(&base, None, "/ui/inbox", &owner);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("type=\"file\""), "{body}");
    assert!(body.contains("x-filename"), "{body}");
    let (status, _) = request_with(&base, None, "/ui/inbox", &[("remote-user", "agent")]);
    assert_eq!(status, 403);
    let (status, body) = ui_upload(&base, "agent", "no.pdf", b"%PDF-1.4".to_vec());
    assert_eq!(status, 403, "{body}");
    assert!(!vault.join("inbox/no.pdf").exists());
    let (status, body) = ui_upload(&base, "owner", "scan%201.pdf", b"%PDF-1.4".to_vec());
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, r#"{"name":"scan 1.pdf"}"#);
    assert_eq!(
        fs::read(vault.join("inbox/scan 1.pdf")).unwrap(),
        b"%PDF-1.4"
    );
    write(
        &vault.join(format!("inbox/labeled-{}.md", &clock::now_utc()[..10])),
        "# Labeled\n\n- old.pdf: topic work, scope global, confidence 0.80, to docs/work/old.pdf.md\n- diary.md: topic journal, scope personal, confidence 0.70, to personal/diary.md\n",
    );
    let (status, body) = request_with(
        &base,
        None,
        "/ui/inbox?uploaded=scan%201.pdf/old.pdf",
        &owner,
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("waiting for the labeler"), "{body}");
    assert!(body.contains("filed: topic work"), "{body}");
    assert!(body.contains("docs/work/old.pdf.md"), "{body}");
    assert!(body.contains("diary.md"), "{body}");
    assert!(!body.contains("labeled-"), "{body}");
}

#[test]
fn a_note_renders_as_markdown_and_every_link_resolves() {
    let tree = Tree::new();
    let vault = &tree.config.vault;
    write(
        &vault.join("projects/shop/links.md"),
        "---\ntitle: Links fixture\nscope: project\nproject: shop\ntags: [alpha, beta]\n---\n\n# Links fixture\n\n## Setup steps\n\n- [[md/journal/hidden|the ledger]]\n- [[public]]\n- [[tenor/other]]\n- [[public#Some Heading]]\n- [[#Setup steps]]\n- [relative](../tenor/other.md)\n- [site](https://example.com/x)\n- [[does-not-exist]]\n- [bad](javascript:alert(1))\n- ![diagram](img/diagram.png)\n- [ ] open task\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n<script>alert(1)</script>\n\n```calc\nhosting = 300 EUR\nhosting * 12 // a year\n1 +\n```\n",
    );
    write(&vault.join("projects/shop/img/diagram.png"), "png bytes");
    let notes = tree.config.source("notes").unwrap().path.clone();
    write(&notes.join("journal/pic.png"), "private bytes");
    ingest::run(&tree.config).unwrap();
    let note = doc_ref(&tree.config, Db::Index, "vault/projects/shop/links.md");
    let hidden = doc_ref(&tree.config, Db::Personal, "notes/journal/hidden.md");
    let public = doc_ref(&tree.config, Db::Index, "vault/projects/shop/public.md");
    let other = doc_ref(&tree.config, Db::Index, "vault/projects/tenor/other.md");
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();
    let owner = [("remote-user", "owner")];

    let (status, body) = request_with(&base, None, &format!("/ui/docs/{note}"), &owner);
    assert_eq!(status, 200, "{body}");
    for want in [
        format!("<a class=\"wiki\" href=\"/ui/docs/{hidden}\">the ledger</a>"),
        format!("<a class=\"wiki\" href=\"/ui/docs/{public}\">public</a>"),
        format!("<a class=\"wiki\" href=\"/ui/docs/{other}\">tenor/other</a>"),
        format!("<a class=\"wiki\" href=\"/ui/docs/{public}#some-heading\">"),
        "<h2 id=\"setup-steps\">".to_string(),
        "<a href=\"#setup-steps\">".to_string(),
        format!("<a href=\"/ui/docs/{other}\">relative</a>"),
        "<a class=\"ext\" href=\"https://example.com/x\" rel=\"noopener noreferrer\">site</a>"
            .to_string(),
        "<a class=\"broken\" title=\"Broken link: no note you can read matches does-not-exist\">"
            .to_string(),
        "<img src=\"/ui/files/vault/projects/shop/img/diagram.png\" alt=\"diagram\"".to_string(),
        "<input type=\"checkbox\" disabled>".to_string(),
        "<th>a</th>".to_string(),
        "<li><a class=\"tag\" href=\"/ui/tags/alpha\">#alpha</a></li>".to_string(),
        "&lt;script&gt;alert(1)&lt;/script&gt;".to_string(),
        "<span class=\"expr\">hosting * 12 // a year</span><output class=\"value\">3600 EUR</output>"
            .to_string(),
        "<span class=\"expr\">1 +</span><output class=\"error\" title=\"unexpected input found\">"
            .to_string(),
    ] {
        assert!(body.contains(&want), "{want}: {body}");
    }
    // The server computes the results, so the reading view loads no calc engine
    assert!(!body.contains("calc.wasm"), "{body}");
    assert!(!body.contains("<script>alert"), "{body}");
    assert!(!body.contains("href=\"javascript"), "{body}");
    assert!(!body.contains("---\ntitle"), "{body}");

    // The agent reads shop and global notes, never the owner's personal notes
    let (status, body) = request_with(
        &base,
        None,
        &format!("/ui/docs/{note}"),
        &[("remote-user", "agent")],
    );
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains(&hidden), "{body}");
    assert!(
        body.contains("matches md/journal/hidden\">the ledger</a>"),
        "{body}"
    );

    let image = "/ui/files/vault/projects/shop/img/diagram.png";
    let (status, body) = request_with(&base, None, image, &owner);
    assert_eq!((status, body.as_str()), (200, "png bytes"));
    let (status, _) = request_with(&base, None, image, &[("remote-user", "agent")]);
    assert_eq!(status, 200);
    let private = "/ui/files/notes/journal/pic.png";
    let (status, _) = request_with(&base, None, private, &owner);
    assert_eq!(status, 200);
    for user in ["agent", "reader"] {
        let (status, _) = request_with(&base, None, private, &[("remote-user", user)]);
        assert_eq!(status, 404, "{user}");
    }
    for path in [
        "/ui/files/vault/projects/shop/%2E%2E/%2E%2E/%2E%2E/acl.toml",
        "/ui/files/vault/projects/shop/links.md",
        "/ui/files/nosuch/x.png",
    ] {
        let (status, _) = request_with(&base, None, path, &owner);
        assert_eq!(status, 404, "{path}");
    }
}

#[test]
fn pages_share_one_catalog_build_and_a_write_updates_it_in_place() {
    let tree = Tree::new();
    write(
        &tree.config.vault.join("projects/shop/links.md"),
        "---\ntitle: Links fixture\nscope: project\nproject: shop\ntags: [alpha]\nrating: 4\n---\n\nSee [[public]] and [[freshnote]].\n",
    );
    ingest::run(&tree.config).unwrap();
    let note = doc_ref(&tree.config, Db::Index, "vault/projects/shop/links.md");
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer.clone(),
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();
    let owner = [("remote-user", "owner")];
    let index = tree.config.index_db();
    catalog::get(&tree.config).unwrap();
    let built = catalog::loads_of(&index);
    assert!(built > 0, "a write path loads the catalog the writer keeps");

    for _ in 0..5 {
        for path in [format!("/ui/docs/{note}"), "/ui/tags/alpha".to_string()] {
            let (status, body) = request_with(&base, None, &path, &owner);
            assert_eq!(status, 200, "{body}");
        }
    }
    assert_eq!(
        catalog::loads_of(&index),
        built,
        "10 page views rebuilt the catalog"
    );
    let (_, body) = request_with(&base, None, &format!("/ui/docs/{note}"), &owner);
    assert!(body.contains("matches freshnote"), "{body}");

    write::remember(
        &writer,
        &Access::all(),
        Remember {
            name: "freshnote".into(),
            title: None,
            body: "A new note.\n".into(),
            doc_type: None,
            scope: "global".into(),
            project: None,
            topic: None,
            agent: "test".into(),
            session: "s".into(),
            idempotency_key: "freshnote".into(),
            propose_always: false,
            always: false,
        },
    )
    .unwrap();
    let (status, body) = request_with(&base, None, &format!("/ui/docs/{note}"), &owner);
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains("matches freshnote"), "{body}");
    assert_eq!(
        catalog::loads_of(&index),
        built,
        "a write rebuilt the catalog"
    );
}

#[test]
fn aliases_resolve_and_tags_list_their_notes_with_schema_columns() {
    let mut tree = Tree::new();
    let vault = tree.config.vault.clone();
    write(
        &vault.join("projects/shop/plan.md"),
        "---\ntitle: Release plan\nscope: project\nproject: shop\naliases: [Big Plan]\ntags: [work/q4]\ndue: 2026-11-02\nrating: 4\ncode: 12\n---\n\nThe release.\n",
    );
    write(
        &vault.join("projects/shop/ref.md"),
        "---\ntitle: Reference\nscope: project\nproject: shop\ndue: 2026-12-01\n---\n\nSee [[Big Plan]] before #work starts.\n",
    );
    write(
        &vault.join("schemas/work.md"),
        "---\ntitle: Work schema\nscope: global\nproperties:\n  due: date\n  rating: number\nrequired: [due]\n---\n\nWork notes.\n",
    );
    write(
        &tree
            .config
            .source("notes")
            .unwrap()
            .path
            .join("journal/private.md"),
        "---\ntitle: Private work\nscope: personal\ntags: [work]\n---\n\nHidden.\n",
    );
    tree.config.properties.insert("code".into(), PropType::Text);
    ingest::run(&tree.config).unwrap();
    let plan = doc_ref(&tree.config, Db::Index, "vault/projects/shop/plan.md");
    let reference = doc_ref(&tree.config, Db::Index, "vault/projects/shop/ref.md");
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();
    let owner = [("remote-user", "owner")];
    let agent = [("remote-user", "agent")];

    let (status, body) = request_with(&base, None, &format!("/ui/docs/{reference}"), &owner);
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains(&format!(
            "<a class=\"wiki\" href=\"/ui/docs/{plan}\">Big Plan</a>"
        )),
        "{body}"
    );

    let (status, body) = request_with(&base, None, &format!("/ui/docs/{plan}"), &owner);
    assert_eq!(status, 200, "{body}");
    for want in [
        format!("<a href=\"/ui/docs/{reference}\">Reference</a>"),
        "See [[<mark>Big Plan</mark>]]".to_string(),
        "<time datetime=\"2026-11-02\">2 Nov 2026</time>".to_string(),
        "<span class=\"num\">4</span>".to_string(),
        "<tr><th>code</th><td>12</td></tr>".to_string(),
        "<a class=\"tag\" href=\"/ui/tags/work/q4\">#work/q4</a>".to_string(),
    ] {
        assert!(body.contains(&want), "{want}: {body}");
    }

    let (_, body) = request_with(&base, None, "/ui/api/complete?q=big%20pl", &owner);
    assert!(body.contains(&format!("/ui/docs/{plan}")), "{body}");

    let (status, body) = request_with(&base, None, "/ui/tags", &owner);
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("<a class=\"tag\" href=\"/ui/tags/work\">#work</a><span class=\"count\">3</span><ul><li><a class=\"tag\" href=\"/ui/tags/work/q4\">#q4</a><span class=\"count\">1</span>"),
        "{body}"
    );
    // The agent cannot read the personal note, so it does not count
    let (_, body) = request_with(&base, None, "/ui/tags", &agent);
    assert!(
        body.contains("#work</a><span class=\"count\">2</span>"),
        "{body}"
    );

    let (status, body) = request_with(&base, None, "/ui/tags/work", &owner);
    assert_eq!(status, 200, "{body}");
    for want in [
        "<th>note</th><th>due</th><th>rating</th></tr>",
        ">schema</a>",
        &format!("<a href=\"/ui/docs/{plan}\">Release plan</a>"),
        "<td><time datetime=\"2026-11-02\">2 Nov 2026</time></td><td><span class=\"num\">4</span></td>",
        "Private work",
    ] {
        assert!(body.contains(want), "{want}: {body}");
    }
    let (_, body) = request_with(&base, None, "/ui/tags/work", &agent);
    assert!(body.contains("Release plan"), "{body}");
    assert!(!body.contains("Private work"), "{body}");
}

#[test]
fn the_status_page_needs_a_login() {
    let tree = Tree::new();
    let owner = token::add(&tree.config, "owner").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    ingest::ingest(&tree.config, &writer).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();
    let (status, _) = request(&base, None, "/ui/status");
    assert_eq!(status, 401);
    let (status, body) = request(&base, Some(&owner), "/ui/status");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("<h1>Status</h1>"), "{body}");
    assert!(body.contains("ingest"), "{body}");
}

#[test]
fn the_ui_tree_lists_sources_by_grant_and_notes_show_their_folders() {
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

    let (status, _) = request(&base, None, "/ui/tree");
    assert_eq!(status, 401);
    let (status, body) = request(&base, Some(&agent), "/ui/tree");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("vault"), "{body}");
    assert!(!body.contains("open=notes"), "{body}");
    let (status, body) = request(&base, Some(&owner), "/ui/tree?open=notes/journal");
    assert_eq!(status, 200, "{body}");
    // The page and the phone's drawer each hold the tree, open at the same folder
    let (drawer, page) = body.split_once("</nav><main").unwrap();
    for part in [drawer, page] {
        assert!(part.contains("Hidden ledger"), "{body}");
        assert!(
            part.contains("data-dir=\"notes/journal\" aria-expanded=\"true\""),
            "{body}"
        );
    }
    assert!(
        drawer.contains("<a href=\"/ui/tree\">Notes</a><button type=\"button\" aria-expanded=\"true\" aria-controls=\"side-tree\">Notes</button>"),
        "{body}"
    );
    assert_eq!(body.matches("id=\"side-tree\"").count(), 1, "{body}");
    assert!(body.contains("<body class=\"tree-page\">"), "{body}");
    assert!(body.contains("open=notes\""), "{body}");
    let (status, body) = request(&base, Some(&agent), "/ui/tree?open=notes/journal");
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains("Hidden ledger"), "{body}");

    let (_, body) = request(&base, Some(&agent), "/ui?q=publicword");
    let at = body.find(">Public plan</a>").unwrap();
    let id = body[..at]
        .rsplit_once("/ui/docs/")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let (status, body) = request(&base, Some(&agent), &format!("/ui/docs/{id}"));
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("href=\"/ui/tree?open=vault/projects\""),
        "{body}"
    );
}

#[test]
fn the_ui_searches_opens_a_note_with_related_notes_and_shows_the_last_eval() {
    let tree = Tree::new();
    let agent = token::add(&tree.config, "agent").unwrap();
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

    let (status, body) = request(&base, None, "/ui");
    assert_eq!(status, 401, "{body}");
    let (status, body) = request_with(&base, None, "/ui", &[("remote-user", "")]);
    assert_eq!(status, 401, "{body}");

    let (status, body) = request(&base, Some(&agent), "/ui");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("<form"), "{body}");
    assert!(body.contains("name=\"q\""), "{body}");
    assert!(body.contains("/ui/eval"), "{body}");

    let (status, body) = request(&base, Some(&agent), "/ui?q=publicword");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("Public plan"), "{body}");
    assert!(body.contains("/ui/docs/"), "{body}");
    assert!(!body.contains("secretword"), "{body}");
    assert!(!body.contains("Hidden ledger"), "{body}");
    let marker = ">Public plan</a>";
    let at = body.find(marker).unwrap_or_else(|| panic!("{body}"));
    let href = body[..at]
        .rsplit_once("href=\"")
        .unwrap_or_else(|| panic!("{body}"))
        .1;
    let id = href
        .strip_prefix("/ui/docs/")
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_else(|| panic!("{body}"));
    assert!(id.starts_with("index:"), "{id}");

    let (status, body) = request(&base, Some(&agent), &format!("/ui/docs/{id}"));
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("Public plan"), "{body}");
    assert!(body.contains("<h2>Similar</h2>"), "{body}");
    assert!(!body.contains("Hidden ledger"), "{body}");
    assert!(!body.contains("secretword"), "{body}");

    let (status, body) = request(&base, Some(&owner), &format!("/ui/docs/{id}"));
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("Hidden ledger"), "{body}");
    assert!(body.contains("/ui/docs/"), "{body}");

    let (status, body) = request(&base, Some(&owner), "/ui/eval");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("No eval has been run yet"), "{body}");

    let queries = tree.config.data_dir.join("queries.toml");
    fs::write(
        &queries,
        r#"
[[queries]]
query = "publicword"
expect = ["vault/projects/shop/public.md"]
"#,
    )
    .unwrap();
    let outcome = eval::run_with(&tree.config, &writer, &queries).unwrap();
    assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);

    let (status, body) = request(&base, Some(&owner), "/ui/eval");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("recall@10"), "{body}");
    assert!(
        body.contains(&format!("{:.3}", outcome.reports[0].recall)),
        "{body}"
    );
    assert!(body.contains("publicword"), "{body}");
    assert!(!body.contains("No eval has been run yet"), "{body}");

    let (status, body) = request(&base, Some(&agent), "/ui/eval");
    assert_eq!(status, 403, "{body}");
    assert!(!body.contains("publicword"), "{body}");
    assert!(!body.contains("recall@10"), "{body}");

    let (status, body) = request_with(&base, None, "/ui?q=secretword", &[("remote-user", "alice")]);
    assert_eq!(status, 403, "{body}");
    assert!(!body.contains("Hidden ledger"), "{body}");
    assert!(!body.contains("secretword"), "{body}");

    let (status, body) = request_with(
        &base,
        Some(&agent),
        "/ui?q=secretword",
        &[("remote-user", "owner")],
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("No notes matched."), "{body}");
    assert!(!body.contains("Hidden ledger"), "{body}");

    let (status, body) = request_with(&base, None, "/ui?q=secretword", &[("remote-user", "agent")]);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("No notes matched."), "{body}");
    assert!(!body.contains("Hidden ledger"), "{body}");

    let (status, body) = request_with(&base, None, "/ui?q=secretword", &[("remote-user", "owner")]);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("Hidden ledger"), "{body}");
    assert!(body.contains("secretword"), "{body}");

    let (status, body) = request_with(&base, None, "/ui/eval", &[("remote-user", "agent")]);
    assert_eq!(status, 403, "{body}");
    assert!(!body.contains("recall@10"), "{body}");

    let (status, body) = request_with(&base, None, "/ui/eval", &[("remote-user", "owner")]);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("recall@10"), "{body}");
}

#[test]
fn the_tasks_page_groups_tasks_and_a_toggle_checks_the_line_hash() {
    let (dir, config, acl) = writable_tree();
    let notes = dir.path().join("notes");
    let todo = "# Todo\n\n- [ ] pay the bill due:2000-01-01\n- [ ] read later\n";
    write(&notes.join("work/todo.md"), todo);
    ingest::run(&config).unwrap();
    let writer = Writer::open(&config).unwrap();
    let server = spawn(config, writer, &acl, "127.0.0.1:0".parse().unwrap()).unwrap();
    let base = server.base();
    let owner = [("remote-user", "owner")];

    let (status, page) = request_with(&base, None, "/ui/tasks", &owner);
    assert_eq!(status, 200, "{page}");
    let overdue = page
        .find(">Overdue</h2>")
        .unwrap_or_else(|| panic!("{page}"));
    let no_date = page
        .find(">No date</h2>")
        .unwrap_or_else(|| panic!("{page}"));
    let bill = page.find("pay the bill").unwrap();
    assert!(overdue < bill && bill < no_date, "{page}");
    let hash = data_hash(&page);

    let toggle = serde_json::json!({ "path": "notes/work/todo.md", "line": 3, "hash": hash });
    let (status, body) = post_with(&base, "/ui/api/task", &owner, &toggle);
    assert_eq!(status, 200, "{body}");
    let flipped = todo.replace("- [ ] pay", "- [x] pay");
    assert_eq!(
        fs::read_to_string(notes.join("work/todo.md")).unwrap(),
        flipped
    );

    // The page still holds the hash of the open line
    let (status, body) = post_with(&base, "/ui/api/task", &owner, &toggle);
    assert_eq!(status, 409, "{body}");
    assert_eq!(
        fs::read_to_string(notes.join("work/todo.md")).unwrap(),
        flipped
    );

    let (_, page) = request_with(&base, None, "/ui/tasks", &owner);
    assert!(!page.contains("pay the bill"), "{page}");
    let (_, page) = request_with(&base, None, "/ui/tasks?done=true", &owner);
    assert!(page.contains(">Done</h2>"), "{page}");
    assert!(page.contains("pay the bill"), "{page}");
}

#[test]
fn embeds_show_the_current_section_stop_at_a_cycle_and_get_returns_a_section() {
    let (dir, config, acl) = writable_tree();
    let notes = dir.path().join("notes");
    let source = "# Source\n\nIntro para.\n\n## Setup\n\nSetup body v1\n\n### Detail\n\nDetail text\n\n## Other\n\nOther section text\n";
    write(&notes.join("source.md"), source);
    write(
        &notes.join("host.md"),
        "# Host\n\nHost intro.\n\n![[source#Setup]]\n",
    );
    write(
        &notes.join("loop-a.md"),
        "# Loop A\n\nA loop text\n\n![[loop-b]]\n",
    );
    write(
        &notes.join("loop-b.md"),
        "# Loop B\n\nB loop text\n\n![[loop-a]]\n",
    );
    ingest::run(&config).unwrap();
    let host = doc_ref(&config, Db::Personal, "notes/host.md");
    let source_id = doc_ref(&config, Db::Personal, "notes/source.md");
    let loop_a = doc_ref(&config, Db::Personal, "notes/loop-a.md");
    let token = token::add(&config, "owner").unwrap();
    let writer = Writer::open(&config).unwrap();
    let server = spawn(config, writer, &acl, "127.0.0.1:0".parse().unwrap()).unwrap();
    let base = server.base();
    let owner = [("remote-user", "owner")];

    let (status, body) = request_with(&base, None, &format!("/ui/docs/{host}"), &owner);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("<div class=\"embed\">"), "{body}");
    assert!(body.contains("Setup body v1"), "{body}");
    assert!(body.contains("Detail text"), "{body}");
    assert!(!body.contains("Intro para."), "{body}");
    assert!(!body.contains("Other section text"), "{body}");

    // The page reads the source file on each view, so an edit shows with no reindex
    write(&notes.join("source.md"), &source.replace("v1", "v2"));
    let (_, body) = request_with(&base, None, &format!("/ui/docs/{host}"), &owner);
    assert!(body.contains("Setup body v2"), "{body}");
    assert!(!body.contains("Setup body v1"), "{body}");

    let (status, body) = request_with(&base, None, &format!("/ui/docs/{loop_a}"), &owner);
    assert_eq!(status, 200, "{body}");
    let page = body.split("<section class=\"backlinks\">").next().unwrap();
    assert_eq!(page.matches("A loop text").count(), 1, "{body}");
    assert_eq!(page.matches("B loop text").count(), 1, "{body}");
    assert!(body.contains("<div class=\"embed cycle\">"), "{body}");
    assert!(body.contains("embeds it"), "{body}");

    let (failed, text) = call(
        &base,
        &token,
        "get",
        &serde_json::json!({ "id": source_id, "section": "setup" }),
    );
    assert!(!failed, "{text}");
    let note: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        note["body"],
        "## Setup\n\nSetup body v2\n\n### Detail\n\nDetail text"
    );
    assert_eq!(note["section"], "Setup");
    assert_eq!(note["cite"], "[[notes/source#Setup]]");
    let backlink = note["backlinks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|link| link["id"] == host.as_str())
        .unwrap_or_else(|| panic!("{text}"));
    assert_eq!(backlink["type"], "embed");
    let (failed, text) = call(
        &base,
        &token,
        "get",
        &serde_json::json!({ "id": source_id, "section": "Nowhere" }),
    );
    assert!(failed, "{text}");
    let (_, text) = call(
        &base,
        &token,
        "get",
        &serde_json::json!({ "id": source_id }),
    );
    let note: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(note["cite"], "[[notes/source]]");
    assert!(
        note["body"].as_str().unwrap().contains("Intro para."),
        "{text}"
    );

    // The copy-link button gives a block an id only when asked
    let (_, page) = request_with(&base, None, &format!("/ui/docs/{source_id}"), &owner);
    assert!(
        page.contains("<p data-block=\"1\">Setup body v2</p>"),
        "{page}"
    );
    let (status, body) = post_with(
        &base,
        "/ui/api/block",
        &owner,
        &serde_json::json!({ "path": "notes/source.md", "block": 1, "hash": data_hash(&page) }),
    );
    assert_eq!(status, 200, "{body}");
    let block: serde_json::Value = serde_json::from_str(&body).unwrap();
    let id = block["id"].as_str().unwrap();
    assert_eq!(block["cite"], format!("[[notes/source#^{id}]]"));
    let text = fs::read_to_string(notes.join("source.md")).unwrap();
    assert!(text.contains(&format!("Setup body v2 ^{id}\n")), "{text}");
    let (_, page) = request_with(&base, None, &format!("/ui/docs/{source_id}"), &owner);
    assert!(
        page.contains(&format!(
            "<p id=\"^{id}\" data-block=\"1\">Setup body v2</p>"
        )),
        "{page}"
    );
    let (status, body) = post_with(
        &base,
        "/ui/api/block",
        &owner,
        &serde_json::json!({ "path": "notes/source.md", "block": 0, "hash": "stale" }),
    );
    assert_eq!(status, 409, "{body}");
}

#[test]
fn the_owner_edits_a_writable_source_and_a_stale_save_gets_both_versions() {
    let (dir, config, acl) = writable_tree();
    let notes = dir.path().join("notes");
    let writer = Writer::open(&config).unwrap();
    let server = spawn(config, writer, &acl, "127.0.0.1:0".parse().unwrap()).unwrap();
    let base = server.base();
    let owner = [("remote-user", "owner")];

    let (_, body) = request_with(&base, None, "/ui?q=oldword", &owner);
    let at = body.find(">Target</a>").unwrap_or_else(|| panic!("{body}"));
    let id = body[..at]
        .rsplit_once("/ui/docs/")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let (status, body) = request_with(&base, None, &format!("/ui/docs/{id}"), &owner);
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("href=\"/ui/edit/notes/work/target.md\""),
        "{body}"
    );

    let (status, page) = request_with(&base, None, "/ui/edit/notes/work/target.md", &owner);
    assert_eq!(status, 200, "{page}");
    assert!(page.contains("oldword here"), "{page}");
    let loaded = data_hash(&page);

    let (status, body) = post_with(
        &base,
        "/ui/api/save",
        &owner,
        &serde_json::json!({ "path": "notes/work/target.md", "text": "# Target\n\nnewword here\n", "hash": loaded }),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        fs::read_to_string(notes.join("work/target.md")).unwrap(),
        "# Target\n\nnewword here\n"
    );
    let (_, body) = request_with(&base, None, "/ui?q=newword", &owner);
    assert!(body.contains("notes/work/target.md"), "{body}");
    let (_, body) = request_with(&base, None, "/ui?q=oldword", &owner);
    assert!(!body.contains("notes/work/target.md"), "{body}");

    // A second editor still holds the hash from before the save
    let (status, body) = post_with(
        &base,
        "/ui/api/save",
        &owner,
        &serde_json::json!({ "path": "notes/work/target.md", "text": "second editor\n", "hash": loaded }),
    );
    assert_eq!(status, 409, "{body}");
    let conflict: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(conflict["error"], "conflict");
    assert!(
        conflict["text"].as_str().unwrap().contains("newword"),
        "{body}"
    );
    assert_ne!(conflict["hash"].as_str().unwrap(), loaded);
    assert!(
        fs::read_to_string(notes.join("work/target.md"))
            .unwrap()
            .contains("newword"),
        "the stale save overwrote the file"
    );

    let (status, body) = post_with(
        &base,
        "/ui/api/preview",
        &owner,
        &serde_json::json!({ "path": "notes/work/linker.md", "text": "*hi* [[target]]" }),
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("<em>hi</em>"), "{body}");
    assert!(body.contains("/ui/docs/"), "{body}");

    let (status, body) = request_with(
        &base,
        None,
        "/ui/api/complete?q=Linker&from=notes/far.md",
        &owner,
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("data-link=\"work/linker\""), "{body}");
    assert!(!body.contains("Create note"), "{body}");
}

#[test]
fn the_search_box_completes_titles_and_a_note_shows_who_links_to_it() {
    let (_dir, config, acl) = writable_tree();
    let writer = Writer::open(&config).unwrap();
    let server = spawn(config, writer, &acl, "127.0.0.1:0".parse().unwrap()).unwrap();
    let base = server.base();
    let owner = [("remote-user", "owner")];
    let agent = [("remote-user", "agent")];

    let (status, body) = request(&base, None, "/ui/assets/app.css");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("--link-missing"), "{body}");
    let (status, body) = request(&base, None, "/ui/assets/app.js");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("/ui/api/complete"), "{body}");
    // A folder opens in place only at the width where the stylesheet makes the left column a drawer
    let phone = "(max-width: 719px)";
    assert!(body.contains(&format!("matchMedia(\"{phone}\")")), "{body}");
    // The client gunzips the module, so the body is wasm only when the server sent the encoding
    let mut wasm = http_agent()
        .get(format!("{base}/ui/assets/calc.wasm"))
        .call()
        .unwrap();
    assert_eq!(wasm.headers()["content-type"], "application/wasm");
    let bytes = wasm.body_mut().read_to_vec().unwrap();
    assert!(bytes.starts_with(b"\0asm"), "{:?}", &bytes[..8]);

    // The stylesheet names each font by hash, and the server serves exactly those names
    let (_, css) = request(&base, None, "/ui/assets/app.css");
    assert!(css.contains(&format!("@media {phone} {{")), "{css}");
    for (name, _) in ui::fonts() {
        assert!(css.contains(&format!("/ui/assets/fonts/{name}")), "{css}");
        let mut font = http_agent()
            .get(format!("{base}/ui/assets/fonts/{name}"))
            .call()
            .unwrap();
        assert_eq!(font.headers()["content-type"], "font/woff2");
        let bytes = font.body_mut().read_to_vec().unwrap();
        assert!(bytes.starts_with(b"wOF2"), "{name}");
    }
    let (status, _) = request(
        &base,
        None,
        "/ui/assets/fonts/schibsted-grotesk-00000000.woff2",
    );
    assert_eq!(status, 404);

    let (status, body) = request_with(&base, None, "/ui/api/complete?q=targ", &owner);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("<h2 class=\"group\">Notes</h2>"), "{body}");
    assert!(body.contains("<mark>Targ</mark>et</a>"), "{body}");
    assert!(body.contains("<span class=\"src\">notes</span>"), "{body}");

    // The last word matches as a prefix of the text while it is typed
    let (_, body) = request_with(&base, None, "/ui/api/complete?q=oldwo", &owner);
    assert!(body.contains("notes/work/target.md"), "{body}");

    let (_, body) = request_with(&base, None, "/ui/api/complete?q=zzqx", &owner);
    assert!(body.contains("Create note ‘zzqx’"), "{body}");
    assert!(body.contains("/ui/new?dir=notes&amp;name=zzqx"), "{body}");
    let (_, body) = request_with(&base, None, "/ui/api/complete?q=zzqx", &agent);
    assert!(!body.contains("Create note"), "{body}");
    let (status, body) = request(&base, None, "/ui/api/complete?q=targ");
    assert_eq!(status, 401, "{body}");

    let (status, body) = request_with(&base, None, "/ui/new?dir=notes&name=zzqx", &owner);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("value=\"zzqx\""), "{body}");

    let (_, body) = request_with(&base, None, "/ui?q=oldword", &owner);
    let at = body.find(">Target</a>").unwrap_or_else(|| panic!("{body}"));
    let id = body[..at]
        .rsplit_once("/ui/docs/")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap()
        .to_string();
    let (status, body) = request_with(&base, None, &format!("/ui/docs/{id}"), &owner);
    assert_eq!(status, 200, "{body}");
    for want in [
        "<h2>Linked from (2)</h2>",
        "See [[<mark>target</mark>]]",
        "Far link [[work/<mark>target</mark>]]",
        "<nav id=\"side\" class=\"side\"",
        "aria-current=\"page\">Target</a>",
        "<nav class=\"crumbs\" aria-label=\"Breadcrumb\"><a href=\"/ui/tree?open=notes\">notes</a>",
    ] {
        assert!(body.contains(want), "{want}: {body}");
    }

    let (status, body) = post_with(
        &base,
        "/ui/api/preview",
        &owner,
        &serde_json::json!({ "path": "notes/work/linker.md", "text": "[[brand new]]" }),
    );
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("/ui/new?dir=notes/work&amp;name=brand%20new"),
        "{body}"
    );
}

#[test]
fn the_owner_creates_today_renames_with_links_and_deletes_to_the_trash() {
    let (dir, config, acl) = writable_tree();
    let notes = dir.path().join("notes");
    let writer = Writer::open(&config).unwrap();
    let server = spawn(config, writer, &acl, "127.0.0.1:0".parse().unwrap()).unwrap();
    let base = server.base();
    let owner = [("remote-user", "owner")];

    let date: String = clock::now_utc().chars().take(10).collect();
    let daily_file = notes.join(format!("journal/{date}-daily.md"));
    let journal = || {
        let mut names: Vec<_> = fs::read_dir(notes.join("journal"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    // A GET offers to create the note and changes no file
    let before = journal();
    let (status, page) = request_with(&base, None, "/ui/tree/today", &owner);
    assert_eq!(status, 200, "{page}");
    assert!(page.contains("Create today's note"), "{page}");
    assert_eq!(journal(), before);
    assert!(!daily_file.exists());

    let (status, body) = post_with(&base, "/ui/tree/today", &owner, &serde_json::json!({}));
    assert_eq!(status, 200, "{body}");
    let location = serde_json::from_str::<serde_json::Value>(&body).unwrap()["url"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(location, format!("/ui/edit/notes/journal/{date}-daily.md"));
    let daily = fs::read_to_string(&daily_file).unwrap();
    assert_eq!(
        daily,
        format!("---\ntitle: Daily {date}\n---\n\n## Tasks for {date}-daily\n")
    );
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .into();
    let response = agent
        .get(format!("{base}/ui/tree/today"))
        .header("remote-user", "owner")
        .call()
        .unwrap();
    let opened = response
        .headers()
        .get("location")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(opened.starts_with("/ui/docs/"), "{opened}");
    let (status, page) = request_with(&base, None, &location, &owner);
    assert_eq!(status, 200, "{page}");

    let (status, body) = post_with(
        &base,
        "/ui/api/create",
        &owner,
        &serde_json::json!({ "dir": "notes/work", "name": "fresh" }),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        fs::read_to_string(notes.join("work/fresh.md")).unwrap(),
        "# fresh\n\n"
    );
    let (status, _) = post_with(
        &base,
        "/ui/api/create",
        &owner,
        &serde_json::json!({ "dir": "notes/work", "name": "fresh.md" }),
    );
    assert_eq!(status, 409);
    for name in ["../escape", ".hidden", "a/../../b"] {
        let (status, body) = post_with(
            &base,
            "/ui/api/create",
            &owner,
            &serde_json::json!({ "dir": "notes/work", "name": name }),
        );
        assert_eq!(status, 400, "{name}: {body}");
    }

    let (status, body) = post_with(
        &base,
        "/ui/api/rename",
        &owner,
        &serde_json::json!({ "from": "notes/work/target.md", "to": "notes/archive/moved" }),
    );
    assert_eq!(status, 200, "{body}");
    assert!(!notes.join("work/target.md").exists());
    assert!(notes.join("archive/moved.md").exists());
    assert_eq!(
        fs::read_to_string(notes.join("work/linker.md")).unwrap(),
        "# Linker\n\nSee [[moved]], [[moved#Target|the target]] and [the file](../archive/moved.md).\n"
    );
    assert_eq!(
        fs::read_to_string(notes.join("far.md")).unwrap(),
        "# Far\n\nFar link [[archive/moved]].\n"
    );
    let (_, body) = request_with(&base, None, "/ui?q=Linker", &owner);
    let at = body
        .find("<mark>Linker</mark></a>")
        .unwrap_or_else(|| panic!("{body}"));
    let id = body[..at]
        .rsplit_once("/ui/docs/")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let (_, body) = request_with(&base, None, &format!("/ui/docs/{id}"), &owner);
    assert!(!body.contains("class=\"broken\""), "{body}");

    let (status, body) = post_with(
        &base,
        "/ui/api/delete",
        &owner,
        &serde_json::json!({ "path": "notes/archive/moved.md" }),
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("notes/.trash/archive/moved.md"), "{body}");
    assert!(!notes.join("archive/moved.md").exists());
    assert!(notes.join(".trash/archive/moved.md").exists());
    let (_, body) = request_with(&base, None, "/ui?q=oldword", &owner);
    assert!(!body.contains("moved.md"), "{body}");
}

#[test]
fn capture_fills_today_and_the_inbox_and_daily_pages_link_their_neighbors() {
    let (dir, config, acl) = writable_tree();
    let notes = dir.path().join("notes");
    write(&notes.join("journal/2026-10-03-sat.md"), "# Sat\n");
    write(&notes.join("journal/2026-10-09-fri.md"), "# Fri\n");
    write(
        &notes.join("templates/meeting.md"),
        "---\ntitle: {{title}}\n---\n\nMet on {{date}} at {{time}}\n",
    );
    ingest::run(&config).unwrap();
    let owner_token = token::add(&config, "owner").unwrap();
    let agent_token = token::add(&config, "agent").unwrap();
    let writer = Writer::open(&config).unwrap();
    let server = spawn(config.clone(), writer, &acl, "127.0.0.1:0".parse().unwrap()).unwrap();
    let base = server.base();
    let owner = [("remote-user", "owner")];
    let date = daily::today();

    let capture = serde_json::json!({ "text": "buy milk", "target": "daily" });
    let (status, _) = post(&base, Some(&agent_token), "/api/capture", &capture);
    assert_eq!(status, 403);
    let (status, body) = post(&base, Some(&owner_token), "/api/capture", &capture);
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains(&format!("notes/journal/{date}-daily.md")),
        "{body}"
    );
    let daily = fs::read_to_string(notes.join(format!("journal/{date}-daily.md"))).unwrap();
    let (head, bullet) = daily.split_once("\n- ").unwrap();
    assert_eq!(
        head,
        format!("---\ntitle: Daily {date}\n---\n\n## Tasks for {date}-daily")
    );
    assert_eq!(&bullet[5..], " buy milk\n");

    // What the bookmarklet's page posts, the page itself is not reachable
    let (status, page) = request_with(
        &base,
        None,
        "/ui/capture?url=http%3A%2F%2F127.0.0.1%3A9%2Fpost&title=A%20post&selection=the%20quote",
        &owner,
    );
    assert_eq!(status, 200, "{page}");
    assert!(page.contains("value=\"http://127.0.0.1:9/post\""), "{page}");
    assert!(page.contains(">the quote</textarea>"), "{page}");
    let (status, body) = post_with(
        &base,
        "/ui/api/capture",
        &owner,
        &serde_json::json!({
            "url": "http://127.0.0.1:9/post",
            "title": "A post",
            "selection": "the quote",
            "target": "inbox",
        }),
    );
    assert_eq!(status, 200, "{body}");
    let inbox =
        fs::read_to_string(dir.path().join(format!("vault/inbox/{date}-a-post.md"))).unwrap();
    assert!(
        inbox.contains("url: \"http://127.0.0.1:9/post\""),
        "{inbox}"
    );
    assert!(
        inbox.ends_with(
            "# A post\n\n[http://127.0.0.1:9/post](<http://127.0.0.1:9/post>)\n\n> the quote\n"
        ),
        "{inbox}"
    );

    let fri = daily::find(&config, &Access::all(), "2026-10-09")
        .unwrap()
        .unwrap();
    let sat = daily::find(&config, &Access::all(), "2026-10-03")
        .unwrap()
        .unwrap();
    let (status, body) = request_with(&base, None, &format!("/ui/docs/{}", fri.id), &owner);
    assert_eq!(status, 200, "{body}");
    for want in [
        format!(
            "<a rel=\"prev\" href=\"/ui/docs/{}\">← 2026-10-03</a>",
            sat.id
        ),
        format!(
            "<td class=\"has\"><a href=\"/ui/docs/{}\">3</a></td>",
            sat.id
        ),
        format!(
            "<td class=\"has\"><a href=\"/ui/docs/{}\" aria-current=\"date\">9</a></td>",
            fri.id
        ),
        "<h2>October 2026</h2>".to_string(),
        "<td><span>4</span></td>".to_string(),
    ] {
        assert!(body.contains(&want), "{want}: {body}");
    }

    for _ in 0..4 {
        let (status, body) = post_with(
            &base,
            "/ui/api/create",
            &owner,
            &serde_json::json!({ "dir": "notes/loose", "name": " " }),
        );
        assert_eq!(status, 200, "{body}");
    }
    let made: Vec<_> = fs::read_dir(notes.join("loose"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(made.len(), 4, "{made:?}");
    for file in made {
        let stem = file.file_stem().unwrap().to_str().unwrap();
        assert!(title::is_placeholder(stem), "{stem}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "");
    }

    let (status, body) = request_with(&base, None, "/ui/new?dir=notes/work", &owner);
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("<option value=\"notes/templates/meeting.md\">meeting</option>"),
        "{body}"
    );
    let (status, body) = post_with(
        &base,
        "/ui/api/create",
        &owner,
        &serde_json::json!({ "dir": "notes/work", "name": "standup", "template": "notes/templates/meeting.md" }),
    );
    assert_eq!(status, 200, "{body}");
    let made = fs::read_to_string(notes.join("work/standup.md")).unwrap();
    assert!(
        made.starts_with(&format!("---\ntitle: standup\n---\n\nMet on {date} at ")),
        "{made}"
    );

    let (failed, text) = call(
        &base,
        &owner_token,
        "note_create",
        &serde_json::json!({
            "path": "notes/work/plan.md",
            "template": "notes/templates/meeting.md",
            "props": { "tags": ["idea"], "status": "draft" },
        }),
    );
    assert!(!failed, "{text}");
    let made = fs::read_to_string(notes.join("work/plan.md")).unwrap();
    assert!(
        made.starts_with("---\ntitle: plan\ntags: [\"idea\"]\nstatus: draft\n---\n"),
        "{made}"
    );
    let (failed, text) = call(
        &base,
        &owner_token,
        "daily_append",
        &serde_json::json!({ "text": "- from an agent", "date": "2026-10-03" }),
    );
    assert!(!failed, "{text}");
    assert_eq!(
        fs::read_to_string(notes.join("journal/2026-10-03-sat.md")).unwrap(),
        "# Sat\n- from an agent\n"
    );
    let (failed, text) = call(
        &base,
        &agent_token,
        "daily_append",
        &serde_json::json!({ "text": "- nope" }),
    );
    assert!(failed && text.starts_with("forbidden"), "{text}");
}

#[test]
fn an_agent_token_and_a_source_without_ui_writable_cannot_write_from_the_ui() {
    let (dir, config, acl) = writable_tree();
    let agent = token::add(&config, "agent").unwrap();
    let owner = token::add(&config, "owner").unwrap();
    let writer = Writer::open(&config).unwrap();
    let server = spawn(config, writer, &acl, "127.0.0.1:0".parse().unwrap()).unwrap();
    let base = server.base();
    let target = dir.path().join("notes/work/target.md");
    let hash = edit::hash(&fs::read(&target).unwrap());
    let bearer = format!("Bearer {agent}");
    let owner_bearer = format!("Bearer {owner}");
    let save =
        serde_json::json!({ "path": "notes/work/target.md", "text": "agent\n", "hash": hash });

    for who in [
        vec![("authorization", bearer.as_str())],
        vec![("remote-user", "agent")],
    ] {
        let (status, body) = post_with(&base, "/ui/api/save", &who, &save.clone());
        assert_eq!(status, 403, "{body}");
        let (status, _) = request_with(&base, None, "/ui/edit/notes/work/target.md", &who);
        assert_eq!(status, 403);
        for (path, body) in [
            (
                "/ui/api/create",
                &serde_json::json!({ "dir": "notes/work", "name": "x" }),
            ),
            (
                "/ui/api/rename",
                &serde_json::json!({ "from": "notes/work/target.md", "to": "notes/x" }),
            ),
            (
                "/ui/api/delete",
                &serde_json::json!({ "path": "notes/work/target.md" }),
            ),
        ] {
            let (status, text) = post_with(&base, path, &who, body);
            assert_eq!(status, 403, "{path}: {text}");
        }
    }
    let (status, _) = post_with(&base, "/ui/api/save", &[], &save);
    assert_eq!(status, 401);
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "# Target\n\noldword here\n"
    );

    // The admin CLI token is the owner, and still cannot write a source without ui_writable
    let with_owner = [("authorization", owner_bearer.as_str())];
    let rule = dir.path().join("vault/global/rule.md");
    let rule_hash = edit::hash(&fs::read(&rule).unwrap());
    let (status, body) = post_with(
        &base,
        "/ui/api/save",
        &with_owner,
        &serde_json::json!({ "path": "vault/global/rule.md", "text": "owner\n", "hash": rule_hash }),
    );
    assert_eq!(status, 403, "{body}");
    for (path, body) in [
        (
            "/ui/api/create",
            &serde_json::json!({ "dir": "vault/global", "name": "x" }),
        ),
        (
            "/ui/api/rename",
            &serde_json::json!({ "from": "vault/global/rule.md", "to": "vault/global/y" }),
        ),
        (
            "/ui/api/delete",
            &serde_json::json!({ "path": "vault/global/rule.md" }),
        ),
    ] {
        let (status, text) = post_with(&base, path, &with_owner, body);
        assert_eq!(status, 403, "{path}: {text}");
    }
    let (status, _) = request_with(&base, Some(&owner), "/ui/edit/vault/global/rule.md", &[]);
    assert_eq!(status, 403);
    assert!(fs::read_to_string(&rule).unwrap().contains("vaultword"));
    let (status, body) = post_with(&base, "/ui/api/save", &with_owner, &save);
    assert_eq!(status, 200, "{body}");
}

#[test]
fn an_extra_daily_folder_shows_only_to_its_readers_and_is_never_written() {
    let (dir, mut config, acl) = writable_tree();
    let (vault, notes) = (dir.path().join("vault"), dir.path().join("notes"));
    for source in &mut config.sources {
        source.ui_writable = source.name == "vault";
    }
    config.daily.folder = "vault/journal".into();
    config.daily.extra_folders = vec!["notes/journal".into()];
    let date = daily::today();
    let extra = notes.join(format!("journal/{date}-diary.md"));
    write(&extra, "# Diary of today\n");
    write(
        &notes.join("journal/2026-10-05-secret.md"),
        "# Hidden diary\n",
    );
    write(
        &notes.join("journal/2026-10-07-secret.md"),
        "# Hidden wednesday\n",
    );
    write(&vault.join("journal/2026-10-07-daily.md"), "# Open day\n");
    ingest::run(&config).unwrap();
    write_acl(
        &acl,
        r#"
        [client.owner]
        grants = [{ scope = "*", perm = "admin" }]
        [client.guest]
        grants = [{ scope = "global", perm = "read" }]
        "#,
    );
    let owner_token = token::add(&config, "owner").unwrap();
    let writer = Writer::open(&config).unwrap();
    let server = spawn(config.clone(), writer, &acl, "127.0.0.1:0".parse().unwrap()).unwrap();
    let base = server.base();
    let owner = [("remote-user", "owner")];

    let day = daily::find(&config, &Access::all(), "2026-10-07")
        .unwrap()
        .unwrap();
    let page = format!("/ui/docs/{}", day.id);
    let (status, body) = request_with(&base, None, &page, &owner);
    assert_eq!(status, 200, "{body}");
    let nav = daily::nav(&config, &Access::all(), &day.path)
        .unwrap()
        .unwrap();
    let hidden = &nav.same_day[1].id;
    let monday = &nav.prev.unwrap().id;
    for want in [
        format!(
            "<a href=\"/ui/docs/{}\" aria-current=\"page\">Open day</a>",
            day.id
        ),
        format!("<a href=\"/ui/docs/{hidden}\">Hidden wednesday</a>"),
        format!("<td class=\"has\"><a href=\"/ui/docs/{monday}\">5</a></td>"),
        format!("<a rel=\"prev\" href=\"/ui/docs/{monday}\">"),
    ] {
        assert!(body.contains(&want), "{want}: {body}");
    }
    let (status, body) = request_with(&base, None, &format!("/ui/docs/{hidden}"), &owner);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("<h2>October 2026</h2>"), "{body}");

    let guest = [("remote-user", "guest")];
    let (status, body) = request_with(&base, None, &page, &guest);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("<h2>October 2026</h2>"), "{body}");
    assert!(body.contains("<td><span>5</span></td>"), "{body}");
    for leak in ["Hidden", "secret", "rel=\"prev\"", "day-notes", "personal:"] {
        assert!(!body.contains(leak), "{leak}: {body}");
    }
    let (status, _) = request_with(&base, None, &format!("/ui/docs/{hidden}"), &guest);
    assert_eq!(status, 403);

    // Today has a note only in the extra folder, so every write makes one in the daily folder
    let own = vault.join(format!("journal/{date}-daily.md"));
    let (status, body) = request_with(&base, None, "/ui/tree/today", &owner);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(&format!("No note for {date} yet")), "{body}");
    let (status, body) = post_with(&base, "/ui/tree/today", &owner, &serde_json::json!({}));
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains(&format!("/ui/edit/vault/journal/{date}-daily.md")),
        "{body}"
    );
    let capture = serde_json::json!({ "text": "buy milk", "target": "daily" });
    let (status, body) = post(&base, Some(&owner_token), "/api/capture", &capture);
    assert_eq!(status, 200, "{body}");
    for (tool, args) in [
        ("daily_append", serde_json::json!({ "text": "- appended" })),
        (
            "task_add",
            serde_json::json!({ "target": "daily", "text": "a task" }),
        ),
    ] {
        let (failed, text) = call(&base, &owner_token, tool, &args);
        assert!(!failed, "{text}");
    }
    let text = fs::read_to_string(&own).unwrap();
    for want in ["buy milk", "- appended", "- [ ] a task"] {
        assert!(text.contains(want), "{want}: {text}");
    }
    assert_eq!(fs::read_to_string(&extra).unwrap(), "# Diary of today\n");
}
