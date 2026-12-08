use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::Connection;

use super::{
    NearEmbedder, Stall, StallHook, Tree, Unstall, config_for, notes_only, operator_tree, paths,
    rarest_by_full_counts, sorted, stuck_writer, wait_for_count, wait_model, write,
};
use crate::read::search::get::TOKEN_TERM_CAP;
use crate::read::search::get::{
    Part, RELATED_DEFAULT, RelatedQuery, get, get_local, get_with, related, similar_with,
};
use crate::read::search::lanes::{matches_up_to, rarest};
use crate::read::search::{identifiers, loose_words, required_words, search, url_for};
use crate::store::acl::{Access, Acl, AclDeny};
use crate::store::db::{Chunk, Doc, Link, Writer};
use crate::store::filters::Filters;
use crate::store::offsets::Offsets;
use crate::store::sqlite::Db;
use crate::testing::NO_WAIT;
use crate::text::props::Props;
use crate::{
    clock, config,
    store::{sqlite, vector},
    upkeep::ingest,
};

#[test]
fn accents_do_not_change_the_result() {
    let tree = Tree::new();
    let with = paths(&tree.search("café"));
    let without = paths(&tree.search("cafe"));
    assert!(
        with.iter().any(|p| p == "vault/projects/shop/cafe.md"),
        "{with:?}"
    );
    assert_eq!(with, without);
}

#[test]
fn a_partial_identifier_matches_through_the_trigram_table() {
    let tree = Tree::new();
    let hits = tree.search("build_full_con");
    assert_eq!(paths(&hits), ["vault/projects/shop/context.md"]);
    assert!(hits[0].snippet.contains('['), "{:?}", hits[0].snippet);
}

#[test]
fn project_filter_keeps_only_that_project() {
    let tree = Tree::new();
    let hits = search(
        &tree.config,
        "café",
        &Filters {
            project: Some("shop".into()),
            ..Filters::default()
        },
    )
    .unwrap()
    .hits;
    assert_eq!(paths(&hits), ["vault/projects/shop/cafe.md"]);
}

#[test]
fn source_filter_keeps_only_that_source_and_carries_its_url() {
    let tree = Tree::new();
    let hits = search(
        &tree.config,
        "café",
        &Filters {
            source: Some("notes".into()),
            ..Filters::default()
        },
    )
    .unwrap()
    .hits;
    assert_eq!(paths(&hits), ["notes/journal/hello.md"]);
    assert_eq!(
        hits[0].url.as_deref(),
        Some("https://notes.example.com/journal/hello.md")
    );
    assert_eq!(hits[0].title, "Hello");
}

#[test]
fn archived_docs_stay_out_until_status_is_asked_for() {
    let tree = Tree::new();
    assert!(
        !paths(&tree.search("café"))
            .iter()
            .any(|p| p == "vault/global/archived.md")
    );
    let hits = search(
        &tree.config,
        "café",
        &Filters {
            status: Some("any".into()),
            ..Filters::default()
        },
    )
    .unwrap()
    .hits;
    assert!(
        paths(&hits).iter().any(|p| p == "vault/global/archived.md"),
        "{hits:?}"
    );
}

#[test]
fn unknown_filters_and_empty_queries_are_errors() {
    let tree = Tree::new();
    for filters in [
        Filters {
            source: Some("nope".into()),
            ..Filters::default()
        },
        Filters {
            scope: Some("nope".into()),
            ..Filters::default()
        },
    ] {
        assert!(search(&tree.config, "café", &filters).is_err());
    }
    assert!(search(&tree.config, "  ...  ", &Filters::default()).is_err());
}

#[test]
fn a_missing_index_is_an_error_and_never_an_empty_list() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_for(dir.path(), dir.path(), dir.path());
    let err = search(&config, "café", &Filters::default()).unwrap_err();
    assert!(err.to_string().contains("missing index"), "{err:#}");
}

#[test]
fn get_lists_outgoing_links_and_backlinks() {
    let tree = Tree::new();
    let id = &tree.search("pão")[0].id;
    let note = get(&tree.config, id).unwrap();
    assert_eq!(note.path, "vault/projects/shop/cafe.md");
    assert_eq!(note.title, "Café da manhã");
    assert_eq!(note.project.as_deref(), Some("shop"));
    assert!(note.body.contains("pão de queijo"), "{}", note.body);
    assert_eq!(
        note.links
            .iter()
            .map(|l| l.path.as_str())
            .collect::<Vec<_>>(),
        ["vault/projects/tenor/other.md"]
    );
    assert_eq!(
        note.backlinks
            .iter()
            .map(|l| l.path.as_str())
            .collect::<Vec<_>>(),
        ["vault/projects/tenor/other.md"]
    );
    assert!(note.broken.is_empty(), "{:?}", note.broken);
}

#[test]
fn similar_notes_skip_the_note_itself_and_its_links() {
    let tree = Tree::new();
    let id = &tree.search("pão")[0].id;
    let note = get(&tree.config, id).unwrap();
    let similar = similar_with(&tree.config, &note, &Access::all()).unwrap();
    let similar: Vec<_> = similar.iter().map(|h| h.path.as_str()).collect();
    assert!(similar.contains(&"notes/journal/hello.md"), "{similar:?}");
    assert!(
        !similar.contains(&"vault/projects/tenor/other.md"),
        "linked notes stay out of similar: {similar:?}"
    );
    assert!(
        !similar.iter().any(|path| path.contains("archived")),
        "{similar:?}"
    );
}

#[test]
fn get_with_lines_returns_exactly_those_lines_of_the_file() {
    let tree = Tree::new();
    let id = &tree.search("pão")[0].id;
    let whole = get(&tree.config, id).unwrap();
    let lines: Vec<&str> = whole.body.split_inclusive('\n').collect();
    assert!(lines.len() >= 5, "{}", whole.body);
    let note = get_local(&tree.config, id, Part::lines("3-5")).unwrap();
    assert_eq!(note.body, lines[2..5].concat());
    assert_eq!(note.lines.as_deref(), Some("3-5"));
    assert_eq!(note.total, Some(lines.len()));

    let total = lines.len();
    let past = get_local(
        &tree.config,
        id,
        Part::lines(&format!("{}-{}", total + 1, total + 9)),
    )
    .unwrap_err()
    .to_string();
    assert!(
        past.contains(&format!("lines 1-{total} are valid")),
        "{past}"
    );
    let turns = Part::turns("1-2");
    let err = get_local(&tree.config, id, turns).unwrap_err().to_string();
    assert!(err.contains("is a note"), "{err}");
    for bad in ["0-2", "5-3", "a-b"] {
        assert!(
            get_local(&tree.config, id, Part::lines(bad)).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn get_rejects_an_unknown_id() {
    let tree = Tree::new();
    assert!(get(&tree.config, "index:9999").is_err());
    assert!(get(&tree.config, "nope:1").is_err());
    assert!(get(&tree.config, "abc").is_err());
}

#[test]
fn tag_and_path_narrow_the_words_and_a_nested_tag_matches() {
    let tree = operator_tree();
    let hits = tree.search("tag:work path:projects/work/ deploy");
    assert_eq!(
        sorted(&hits),
        ["vault/projects/work/a.md", "vault/projects/work/b.md"]
    );
    assert_eq!(
        sorted(&tree.search("tag:#work/ops")),
        ["vault/projects/work/b.md"]
    );
    assert_eq!(
        sorted(&tree.search("file:c.md deploy")),
        ["vault/projects/home/c.md"]
    );
    assert_eq!(
        sorted(&tree.search("-tag:work deploy")),
        ["vault/notes/d.md"]
    );
}

#[test]
fn a_property_and_its_negation_split_the_set() {
    let tree = operator_tree();
    let done = sorted(&tree.search("[status:done]"));
    let rest = sorted(&tree.search("-[status:done]"));
    assert_eq!(done, ["vault/notes/d.md", "vault/projects/work/a.md"]);
    assert!(rest.contains(&"vault/projects/work/b.md".to_string()));
    assert!(rest.contains(&"vault/projects/home/c.md".to_string()));
    assert!(done.iter().all(|path| !rest.contains(path)));
    assert_eq!(rest.len() + done.len(), 5, "{rest:?}");
    assert_eq!(sorted(&tree.search("[status]")).len(), 3);
}

#[test]
fn a_section_matches_only_when_both_words_fall_in_it() {
    let tree = operator_tree();
    assert_eq!(
        sorted(&tree.search("section:\"Next steps\" brain")),
        ["vault/projects/work/a.md"]
    );
    assert_eq!(
        sorted(&tree.search("line:(brain ships)")),
        ["vault/projects/work/a.md"]
    );
    assert_eq!(
        sorted(&tree.search("task-todo:deploy")),
        ["vault/projects/work/a.md"]
    );
    assert!(tree.search("task-done:deploy").is_empty());
}

#[test]
fn or_negation_and_unknown_operators_never_error() {
    let tree = operator_tree();
    assert_eq!(
        sorted(&tree.search("shed OR elsewhere")),
        ["vault/notes/d.md", "vault/projects/home/c.md"]
    );
    assert!(!paths(&tree.search("deploy -shed")).contains(&"vault/projects/home/c.md".to_string()));
    assert_eq!(
        sorted(&tree.search("\"deploy the shed\"")),
        ["vault/projects/home/c.md"]
    );
    // Unknown operators are words, and the chunk holding them all comes first
    assert_eq!(
        paths(&tree.search("deploy shed:the"))
            .first()
            .map(String::as_str),
        Some("vault/projects/home/c.md")
    );
    assert!(tree.search("tag:nothing").is_empty());
}

#[test]
fn loose_words_drop_common_words_and_repeats() {
    assert_eq!(
        loose_words("What is Gina's favorite style of dance? Dance!"),
        "\"gina\" OR \"favorite\" OR \"style\" OR \"dance\""
    );
    // One uncommon word stands alone, and stopwords alone give nothing
    assert_eq!(loose_words("the dance"), "\"dance\"");
    assert_eq!(loose_words("what is it"), "");
}

#[test]
fn the_session_fallback_keeps_the_rarest_words_within_the_window() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    fs::create_dir_all(&notes).unwrap();
    for n in 0..3 {
        let rare = if n == 0 { " zebrafinch" } else { "" };
        write(
            &data.join(format!("raw/claude/2026-10/s{n}.md")),
            &format!(
                "---\nname: s{n}\ntitle: session {n}\ntype: session\nscope: project\nproject: shop\nstatus: active\nagent: claude\n---\n\n# session {n}\n\n## user\n\ndeploy notes{rare}\n"
            ),
        );
    }
    let config = config_for(&vault, &notes, &data);
    ingest::run(&config).unwrap();
    let conn = sqlite::reader(&config.index_db()).unwrap();
    let loose = "\"deploy\" OR \"zebrafinch\"";
    assert_eq!(
        rarest(&conn, "session_fts", loose, 1).unwrap(),
        "\"zebrafinch\""
    );
    // The OR matches 3 rows, so a window of 3 or more cuts nothing and keeps the query as it is
    assert_eq!(rarest(&conn, "session_fts", loose, 3).unwrap(), loose);
    assert_eq!(rarest(&conn, "session_fts", loose, 100).unwrap(), loose);
}

#[test]
fn the_first_pass_requires_the_uncommon_words_and_not_the_stopwords() {
    let query = "what is the color of the kayak";
    let loose = loose_words(query);
    assert_eq!(
        required_words("every word".into(), &loose),
        "\"color\" \"kayak\""
    );
    // One uncommon word is required alone: "what" and "is" are not in the chunk that answers
    assert_eq!(
        required_words("every word".into(), &loose_words("what is vaultkeeper")),
        "\"vaultkeeper\""
    );
    // Only stopwords: every word stays required
    assert_eq!(
        required_words("\"what\" \"is\" \"it\"".into(), &loose_words("what is it")),
        "\"what\" \"is\" \"it\""
    );
}

#[test]
fn a_question_with_one_uncommon_word_finds_a_chunk_without_its_stopwords() {
    let tree = notes_only(&[(
        "global/secrets.md",
        "---\nscope: global\n---\n\n# Secrets\n\nVaultkeeper keeps every credential behind a fingerprint.\n",
    )]);
    let hits = paths(&tree.search("what is vaultkeeper"));
    assert_eq!(hits, ["vault/global/secrets.md"]);
}

#[test]
fn capped_counts_keep_the_words_the_full_counts_kept() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    fs::create_dir_all(&notes).unwrap();
    // deploy and notes are in all 8 sessions, kayak in 4, heron in 2, zebrafinch in 1
    for n in 0..8 {
        let mut words = String::from("deploy notes");
        for (word, every) in [("kayak", 2), ("heron", 4), ("zebrafinch", 8)] {
            if n % every == 0 {
                words.push(' ');
                words.push_str(word);
            }
        }
        write(
            &data.join(format!("raw/claude/2026-10/s{n}.md")),
            &format!(
                "---\nname: s{n}\ntitle: session {n}\ntype: session\nscope: project\nproject: shop\nstatus: active\nagent: claude\n---\n\n# session {n}\n\n## user\n\n{words}\n"
            ),
        );
    }
    let config = config_for(&vault, &notes, &data);
    ingest::run(&config).unwrap();
    let conn = sqlite::reader(&config.index_db()).unwrap();
    assert_eq!(
        matches_up_to(&conn, "session_fts", "\"deploy\"", usize::MAX).unwrap(),
        8
    );
    assert_eq!(
        matches_up_to(&conn, "session_fts", "\"deploy\"", 3).unwrap(),
        3
    );
    let queries = [
        "\"deploy\" OR \"notes\"",
        "\"notes\" OR \"deploy\" OR \"kayak\"",
        "\"deploy\" OR \"kayak\" OR \"heron\" OR \"zebrafinch\"",
        "\"zebrafinch\" OR \"heron\" OR \"notes\"",
        "\"kayak\" OR \"heron\"",
        "\"deploy\" OR \"absent\"",
    ];
    for loose in queries {
        for window in 0..10 {
            assert_eq!(
                rarest(&conn, "session_fts", loose, window).unwrap(),
                rarest_by_full_counts(&conn, loose, window),
                "{loose} within {window}"
            );
        }
    }
    // Every word is past the window, so the exact counts still pick the rarest
    assert_eq!(
        rarest(&conn, "session_fts", "\"deploy\" OR \"kayak\"", 2).unwrap(),
        "\"kayak\""
    );
}

#[test]
fn a_query_names_its_paths_constants_and_numbers_as_phrases() {
    assert_eq!(
        identifiers(
            "In src/github/http.rs, what does GhHttp do on a 401-retry in PR 2368?",
            ""
        ),
        "\"src github http rs\" AND \"ghhttp\" AND \"401 retry\" AND \"2368\""
    );
    // The query's words rank the chunks that hold the identifier, and an acronym is a plain word
    assert_eq!(
        identifiers(
            "default of KEEPER_POINTS_MAX_IXS for the TAO job",
            "default OR job"
        ),
        "(\"keeper points max ixs\") AND (default OR job)"
    );
    // Names, plain words, years and short numbers are not identifiers
    assert_eq!(
        identifiers(
            "When did Caroline go to the long-term group in May 2023?",
            "caroline OR group"
        ),
        ""
    );
    assert_eq!(identifiers("what happened on 16 November", ""), "");
}

#[test]
fn get_does_not_wait_on_a_busy_writer_to_log_its_use() {
    let release = Arc::new(AtomicBool::new(false));
    let hook: StallHook = Arc::new(Mutex::new(None));
    let (dir, config, writer) = stuck_writer(&Arc::new(AtomicBool::new(true)));
    let _unstall = Unstall(Arc::clone(&release), Arc::clone(&hook));
    write(
        &dir.path().join("vault/slow.md"),
        "backlogprobe lives in this note",
    );
    writer
        .apply_nowait(Box::new(Stall(Arc::clone(&release))))
        .unwrap();

    let started = Instant::now();
    let note = get_with(&config, &writer, "index:1", &Access::all()).unwrap();
    assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
    assert_eq!(note.path, "vault/slow.md");
    wait_for_count(&config.index_db(), "SELECT COUNT(*) FROM uses", 0);

    release.store(true, Ordering::SeqCst);
    wait_for_count(&config.index_db(), "SELECT COUNT(*) FROM uses", 1);
    wait_for_count(&config.index_db(), "SELECT COUNT(*) FROM queries", 1);
}

#[test]
fn related_prefers_vectors_over_token_overlap_and_hides_personal_notes() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("notes");
    let data = dir.path().join("data");
    fs::create_dir_all(&vault).unwrap();
    fs::create_dir_all(&notes).unwrap();
    fs::create_dir_all(&data).unwrap();
    let config = config_for(&vault, &notes, &data);
    let writer = Writer::spawn_with(
        &config.index_db(),
        &config.personal_db(),
        Some(Box::new(NearEmbedder)),
        None,
        None,
    )
    .unwrap();
    let put = |db: Db, path: &str, scope: &str, text: &str| {
        writer
            .upsert_doc(
                db,
                Doc {
                    path: path.to_string(),
                    hash: path.to_string(),
                    rev: 1,
                    title: path.to_string(),
                    doc_type: "note".into(),
                    scope: scope.into(),
                    project: None,
                    status: "active".into(),
                    created: None,
                    updated: None,
                    agent: None,
                    source: None,
                    name: None,
                    always: false,
                    props: Props::default(),
                },
                vec![Chunk {
                    ordinal: 0,
                    heading: None,
                    text: text.to_string(),
                    start: None,
                }],
                vec![],
            )
            .unwrap()
    };
    let linked_id = put(
        Db::Index,
        "vault/linked.md",
        "global",
        "unrelated boats harbours",
    );
    put(
        Db::Index,
        "vault/near.md",
        "global",
        "VECTORNEAR boatword riverword",
    );
    put(
        Db::Index,
        "vault/far.md",
        "global",
        "VECTORFAR sourceword uniqueword",
    );
    let source_id = put(
        Db::Index,
        "vault/source.md",
        "global",
        "VECTORNEAR sourceword uniqueword",
    );
    let secret_id = put(
        Db::Personal,
        "notes/secret.md",
        "personal",
        "VECTORNEAR secretword",
    );
    writer
        .set_links(
            Db::Index,
            source_id,
            vec![Link {
                dst: format!("index:{linked_id}"),
                embed: false,
            }],
        )
        .unwrap();
    wait_model(&config.index_db(), "near-model", 4);
    wait_model(&config.personal_db(), "near-model", 1);
    let access = Acl::parse(
        r#"
        [client.agent]
        grants = [
          { scope = "global", perm = "read" },
          { scope = "project", project = "shop", perm = "write" },
        ]
        "#,
    )
    .unwrap()
    .access_for("agent");
    let found = related(
        &config,
        &RelatedQuery {
            id: &format!("index:{source_id}"),
            project: None,
            source: None,
            limit: RELATED_DEFAULT,
        },
        &access,
    )
    .unwrap();
    assert!(
        found
            .similar
            .first()
            .is_some_and(|item| item.path.contains("near")),
        "{:?}",
        found.similar
    );
    assert!(
        found.linked.iter().any(|item| item.path.contains("linked")),
        "{:?}",
        found.linked
    );
    let denied = related(
        &config,
        &RelatedQuery {
            id: &format!("personal:{secret_id}"),
            project: None,
            source: None,
            limit: RELATED_DEFAULT,
        },
        &access,
    )
    .unwrap_err();
    assert!(denied.downcast_ref::<AclDeny>().is_some());
    let flat = format!("{found:?}");
    assert!(!flat.contains("secret"), "{flat}");
}

#[test]
fn the_token_fallback_skips_terms_found_in_more_chunks_than_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("notes");
    let data = dir.path().join("data");
    fs::create_dir_all(&vault).unwrap();
    fs::create_dir_all(&notes).unwrap();
    fs::create_dir_all(&data).unwrap();
    let config = config_for(&vault, &notes, &data);
    let writer =
        Writer::spawn_with(&config.index_db(), &config.personal_db(), None, None, None).unwrap();
    let put = |path: &str, text: String| {
        writer
            .upsert_doc(
                Db::Index,
                Doc {
                    path: path.to_string(),
                    hash: path.to_string(),
                    rev: 1,
                    title: path.to_string(),
                    doc_type: "note".into(),
                    scope: "global".into(),
                    project: None,
                    status: "active".into(),
                    created: None,
                    updated: None,
                    agent: None,
                    source: None,
                    name: None,
                    always: false,
                    props: Props::default(),
                },
                vec![Chunk {
                    ordinal: 0,
                    heading: None,
                    text,
                    start: None,
                }],
                vec![],
            )
            .unwrap()
    };
    let common = "that with this from have";
    let source_id = put("vault/source.md", common.to_string());
    for i in 0..TOKEN_TERM_CAP + 10 {
        put(&format!("vault/common-{i}.md"), common.to_string());
    }
    let query = RelatedQuery {
        id: &format!("index:{source_id}"),
        project: None,
        source: None,
        limit: RELATED_DEFAULT,
    };
    let found = related(&config, &query, &Access::all()).unwrap();
    assert!(found.similar.is_empty(), "{:?}", found.similar);

    let rare_id = put("vault/rare.md", format!("{common} zebrafish"));
    let rare_query = RelatedQuery {
        id: &format!("index:{rare_id}"),
        project: None,
        source: None,
        limit: RELATED_DEFAULT,
    };
    let found = related(&config, &rare_query, &Access::all()).unwrap();
    assert!(
        found.similar.is_empty(),
        "no other note holds the rare term"
    );
    put("vault/mate.md", "zebrafish".to_string());
    let found = related(&config, &rare_query, &Access::all()).unwrap();
    assert_eq!(found.similar.len(), 1, "{:?}", found.similar);
}

#[test]
fn the_token_fallback_finds_two_rare_words_in_a_note_of_five_hundred_words() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("notes");
    let data = dir.path().join("data");
    fs::create_dir_all(&vault).unwrap();
    fs::create_dir_all(&notes).unwrap();
    fs::create_dir_all(&data).unwrap();
    let config = config_for(&vault, &notes, &data);
    let writer =
        Writer::spawn_with(&config.index_db(), &config.personal_db(), None, None, None).unwrap();
    let put = |path: &str, text: String| {
        writer
            .upsert_doc(
                Db::Index,
                Doc {
                    path: path.to_string(),
                    hash: path.to_string(),
                    rev: 1,
                    title: path.to_string(),
                    doc_type: "note".into(),
                    scope: "global".into(),
                    project: None,
                    status: "active".into(),
                    created: None,
                    updated: None,
                    agent: None,
                    source: None,
                    name: None,
                    always: false,
                    props: Props::default(),
                },
                vec![Chunk {
                    ordinal: 0,
                    heading: None,
                    text,
                    start: None,
                }],
                vec![],
            )
            .unwrap()
    };
    // Thirty common words, each in every note, fill the top of the source's frequency list
    let common: Vec<String> = (0..30).map(|i| format!("common{i:02}")).collect();
    let common_text = common.join(" ");
    let body = common
        .iter()
        .cycle()
        .take(480)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    let source_id = put(
        "vault/source.md",
        format!("{body} zebrafish quokkawombat {common_text}"),
    );
    for i in 0..TOKEN_TERM_CAP + 10 {
        put(&format!("vault/common-{i}.md"), common_text.clone());
    }
    let mate_id = put("vault/mate.md", "zebrafish quokkawombat".to_string());
    let query = RelatedQuery {
        id: &format!("index:{source_id}"),
        project: None,
        source: None,
        limit: RELATED_DEFAULT,
    };
    let found = related(&config, &query, &Access::all()).unwrap();
    assert!(
        found.similar.iter().any(|s| s.path == "vault/mate.md"),
        "{mate_id} {:?}",
        found.similar
    );
}

#[test]
fn the_rare_term_cap_follows_the_chunk_count_after_the_ids_churn() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("notes");
    let data = dir.path().join("data");
    fs::create_dir_all(&vault).unwrap();
    fs::create_dir_all(&notes).unwrap();
    fs::create_dir_all(&data).unwrap();
    let config = config_for(&vault, &notes, &data);
    let writer =
        Writer::spawn_with(&config.index_db(), &config.personal_db(), None, None, None).unwrap();
    let put_chunks = |path: &str, hash: String, chunks: Vec<Chunk>| {
        writer
            .upsert_doc(
                Db::Index,
                Doc {
                    path: path.to_string(),
                    hash,
                    rev: 1,
                    title: path.to_string(),
                    doc_type: "note".into(),
                    scope: "global".into(),
                    project: None,
                    status: "active".into(),
                    created: None,
                    updated: None,
                    agent: None,
                    source: None,
                    name: None,
                    always: false,
                    props: Props::default(),
                },
                chunks,
                vec![],
            )
            .unwrap()
    };
    let put = |path: &str, text: String| {
        let chunk = Chunk {
            ordinal: 0,
            heading: None,
            text,
            start: None,
        };
        put_chunks(path, path.to_string(), vec![chunk])
    };
    // Thirty common words, each in every note, fill the top of the source's frequency list
    let common: Vec<String> = (0..30).map(|i| format!("common{i:02}")).collect();
    let common_text = common.join(" ");
    let body = common
        .iter()
        .cycle()
        .take(480)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    let source_id = put(
        "vault/source.md",
        format!("{body} zebrafish quokkawombat {common_text}"),
    );
    for i in 0..TOKEN_TERM_CAP + 10 {
        put(&format!("vault/common-{i}.md"), common_text.clone());
    }
    // Two notes edited in turn, so each edit takes ids above the other's live chunks
    for round in 0..80 {
        let chunks = (0..100)
            .map(|ordinal| Chunk {
                ordinal,
                heading: None,
                text: format!("churn{round}x{ordinal}"),
                start: None,
            })
            .collect();
        put_chunks(
            &format!("vault/churn-{}.md", round % 2),
            format!("{round}"),
            chunks,
        );
    }
    put("vault/churn-0.md", "churned".to_string());
    put("vault/churn-1.md", "churned".to_string());
    let mate_id = put("vault/mate.md", "zebrafish quokkawombat".to_string());
    let query = RelatedQuery {
        id: &format!("index:{source_id}"),
        project: None,
        source: None,
        limit: RELATED_DEFAULT,
    };
    let conn = rusqlite::Connection::open(config.index_db()).unwrap();
    let (count, max_id): (i64, i64) = conn
        .query_row("SELECT count(*), max(id) FROM chunks", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert!(max_id >= 30 * count, "{max_id} ids for {count} chunks");
    let found = related(&config, &query, &Access::all()).unwrap();
    assert!(
        found.similar.iter().any(|s| s.path == "vault/mate.md"),
        "{mate_id} {:?}",
        found.similar
    );
}

#[test]
fn related_scans_the_vectors_once_per_db_for_a_twenty_chunk_note() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("notes");
    let data = dir.path().join("data");
    fs::create_dir_all(&vault).unwrap();
    fs::create_dir_all(&notes).unwrap();
    fs::create_dir_all(&data).unwrap();
    let config = config_for(&vault, &notes, &data);
    let writer = Writer::spawn_with(
        &config.index_db(),
        &config.personal_db(),
        Some(Box::new(NearEmbedder)),
        None,
        None,
    )
    .unwrap();
    let put = |db: Db, path: &str, scope: &str, texts: Vec<String>| {
        writer
            .upsert_doc(
                db,
                Doc {
                    path: path.to_string(),
                    hash: path.to_string(),
                    rev: 1,
                    title: path.to_string(),
                    doc_type: "note".into(),
                    scope: scope.into(),
                    project: None,
                    status: "active".into(),
                    created: None,
                    updated: None,
                    agent: None,
                    source: None,
                    name: None,
                    always: false,
                    props: Props::default(),
                },
                texts
                    .into_iter()
                    .enumerate()
                    .map(|(ordinal, text)| Chunk {
                        ordinal: i64::try_from(ordinal).unwrap(),
                        heading: None,
                        text,
                        start: None,
                    })
                    .collect(),
                vec![],
            )
            .unwrap()
    };
    let chunks = (0..20).map(|i| format!("VECTORNEAR part {i}")).collect();
    let source_id = put(Db::Index, "vault/source.md", "global", chunks);
    put(
        Db::Index,
        "vault/near.md",
        "global",
        vec!["VECTORNEAR".into()],
    );
    put(
        Db::Index,
        "vault/far.md",
        "global",
        vec!["VECTORFAR".into()],
    );
    put(
        Db::Personal,
        "notes/diary.md",
        "personal",
        vec!["VECTORNEAR".into()],
    );
    wait_model(&config.index_db(), "near-model", 22);
    wait_model(&config.personal_db(), "near-model", 1);
    let query = RelatedQuery {
        id: &format!("index:{source_id}"),
        project: None,
        source: None,
        limit: RELATED_DEFAULT,
    };
    // The first call loads the vectors of each file, which a server does at open
    related(&config, &query, &Access::all()).unwrap();
    let before = vector::scans();
    let found = related(&config, &query, &Access::all()).unwrap();
    assert_eq!(vector::scans() - before, 2, "one pass per database");
    let paths: Vec<&str> = found.similar.iter().map(|s| s.path.as_str()).collect();
    assert_eq!(paths[..2], ["notes/diary.md", "vault/near.md"], "{paths:?}");
}

#[test]
fn a_note_hit_carries_the_line_its_chunk_starts_at() {
    // Every line is unique, so a chunk's first line names one line of the file
    let mut content =
        String::from("---\nname: lines\ntitle: Lines\nscope: global\n---\n\n# Lines\n");
    let words = ["quokka", "narwhal", "axolotl", "pangolin"];
    let mut row = 0;
    for word in words {
        let _ = write!(content, "\n## About the {word}\n\n");
        for _ in 0..60 {
            row += 1;
            let _ = writeln!(
                content,
                "Row {row} says the {word} walks past the old harbour before the tide turns."
            );
        }
    }
    let tree = notes_only(&[("global/lines.md", &content)]);
    let conn = sqlite::open_reader(&tree.config.index_db()).unwrap();
    let chunks: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM chunks c JOIN docs d ON d.id = c.doc_id
             WHERE d.path = 'vault/global/lines.md'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(chunks > 2, "{chunks} chunks");

    let mut lines = HashSet::new();
    for word in words {
        let hits = tree.search(word);
        let hit = hits
            .iter()
            .find(|hit| hit.path == "vault/global/lines.md")
            .unwrap();
        let text: String = conn
            .query_row(
                "SELECT text FROM chunks WHERE id = ?1",
                [hit.chunk_id],
                |r| r.get(0),
            )
            .unwrap();
        let first = text.trim_start().lines().next().unwrap();
        let at = content.find(first).unwrap();
        assert_eq!(content.matches(first).count(), 1, "{first}");
        let line = 1 + content[..at].matches('\n').count();
        assert_eq!(hit.line, Some(line), "{word}: {first}");
        lines.insert(line);
    }
    assert!(lines.len() > 1, "{lines:?}");

    // A file that changed since the index holds another text at the offset, so the hit has no line
    fs::write(
        tree.config.vault.join("global/lines.md"),
        content.replace("Row", "Entry"),
    )
    .unwrap();
    let hits = tree.search("pangolin");
    assert_eq!(hits[0].line, None);
}

#[test]
fn an_older_note_gets_its_offsets_once_and_a_changed_one_stays_without() {
    let mut content = String::from("---\nname: old\ntitle: Old\nscope: global\n---\n\n# Old\n");
    let words = ["quokka", "narwhal", "axolotl", "pangolin"];
    let mut row = 0;
    for word in words {
        let _ = write!(content, "\n## About the {word}\n\n");
        for _ in 0..60 {
            row += 1;
            let _ = writeln!(
                content,
                "Row {row} says the {word} walks past the old harbour before the tide turns."
            );
        }
    }
    let changed =
        "---\nname: moved\ntitle: Moved\nscope: global\n---\n\n# Moved\n\nThe wombat sleeps.\n";
    // More notes than one step reads, so the fill runs on the writer between commands
    let mut files: Vec<(String, String)> = (0..60)
        .map(|n| {
            (
                format!("global/filler-{n}.md"),
                format!("# Filler {n}\n\nfiller body {n}\n"),
            )
        })
        .collect();
    files.push(("global/old.md".to_string(), content.clone()));
    files.push(("global/moved.md".to_string(), changed.to_string()));
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(rel, text)| (rel.as_str(), text.as_str()))
        .collect();
    let tree = notes_only(&files);
    // The index as a release before offsets left it, and a file edited since
    let conn = Connection::open(tree.config.index_db()).unwrap();
    conn.execute_batch(
        "UPDATE chunks SET byte_start = NULL; DELETE FROM scrubs WHERE name = 'offsets';",
    )
    .unwrap();
    fs::write(
        tree.config.vault.join("global/moved.md"),
        changed.replace("sleeps", "wakes"),
    )
    .unwrap();
    let starts = |path: &str| -> Vec<Option<i64>> {
        let mut stmt = conn
            .prepare(
                "SELECT c.byte_start FROM chunks c JOIN docs d ON d.id = c.doc_id
                 WHERE d.path = ?1 ORDER BY c.ordinal",
            )
            .unwrap();
        stmt.query_map([path], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let indexed = |path: &str| -> (String, i64) {
        conn.query_row(
            "SELECT group_concat(c.text, '|'), sum(c.id) FROM chunks c JOIN docs d ON d.id = c.doc_id
             WHERE d.path = ?1",
            [path],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };
    let before = indexed("vault/global/old.md");

    let writer = Writer::open(&tree.config).unwrap();
    let deadline = Instant::now() + NO_WAIT;
    loop {
        let (jobs, _) = writer.jobs().snapshot(clock::now_secs());
        if jobs.get("offsets").is_some_and(|job| job.last_ok.is_some()) {
            break;
        }
        assert!(Instant::now() < deadline, "the fill never ended: {jobs:?}");
        thread::sleep(Duration::from_millis(10));
    }
    drop(writer);
    let filled = starts("vault/global/old.md");
    assert!(filled.len() > 2, "{filled:?}");
    assert!(filled.iter().all(Option::is_some), "{filled:?}");
    assert_eq!(starts("vault/global/moved.md"), [None]);
    // Only the offsets changed, so each chunk keeps its id, its text and with them its vector and FTS row
    assert_eq!(indexed("vault/global/old.md"), before);

    for word in words {
        let hits = tree.search(word);
        let hit = hits
            .iter()
            .find(|hit| hit.path == "vault/global/old.md")
            .unwrap();
        let text: String = conn
            .query_row(
                "SELECT text FROM chunks WHERE id = ?1",
                [hit.chunk_id],
                |r| r.get(0),
            )
            .unwrap();
        let first = text.trim_start().lines().next().unwrap();
        let at = content.find(first).unwrap();
        let line = 1 + content[..at].matches('\n').count();
        assert_eq!(hit.line, Some(line), "{word}: {first}");
    }

    // The marker ends the fill, so a later start reads no file again
    let personal = Connection::open(tree.config.personal_db()).unwrap();
    let again = Offsets::new(Arc::default(), Some(&tree.config), &conn, &personal);
    assert_eq!(again.wait(), None);
}

#[test]
fn url_path_is_the_path_encoded_for_a_link_and_path_stays_as_written() {
    let config = config::parse(
        "vault = \"/v\"\ndata_dir = \"/d\"\n[[sources]]\nname = \"notes\"\npath = \"/n\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = true\nurl_template = \"obsidian://open?vault=V&file={url_value}&at={url_path}&raw={path}\"\n",
    )
    .unwrap();
    assert_eq!(
        url_for(&config, "notes/My Day/Diário.md").as_deref(),
        Some(
            "obsidian://open?vault=V&file=My%20Day%2FDi%C3%A1rio.md&at=My%20Day/Di%C3%A1rio.md&raw=My Day/Diário.md"
        )
    );
}
