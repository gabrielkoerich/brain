use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::{
    CountingReranker, LastWins, SlowReranker, bare_writer, cand, empty_config, notes_only, paths,
    pooled, upsert_chunks, writer_with,
};
use crate::ml::gpu::fake::Fake;
use crate::read::search::SPENT;
use crate::read::search::lanes::{RERANK_ENDS, TITLE_WEIGHT};
use crate::read::search::rank::{FILTERED, JOINED, SNIPPETS};
use crate::read::search::rank::{
    drop_near_duplicates, final_order, fuse, rrf, shift_tail_below, titled,
};
use crate::read::search::trace::Trace;
use crate::read::search::{
    Candidate, Pooled, RankFilter, loose_words, meaning_words, search, search_with,
};
use crate::store::acl::Access;
use crate::store::filters::{Ask, Filters, filter_sql};
use crate::store::sqlite::{Db, fold};
use crate::store::vector::OVERFETCH;
use crate::testing::{BLOCKED, NO_WAIT};
use crate::{
    clock, eval,
    store::{sqlite, vector},
};

#[test]
fn rrf_includes_knn_ranks() {
    let bm25 = vec![cand(1, 1), cand(2, 2)];
    let knn = vec![cand(2, 2)];
    let fused = rrf(&[(1.0, bm25), (1.0, knn)]);
    assert!(fused[&(Db::Index, 2)] > fused[&(Db::Index, 1)], "{fused:?}");
}

#[test]
fn a_superseded_note_ranks_below_the_note_that_supersedes_it() {
    let tree = notes_only(&[
        (
            "a-old.md",
            "---\nname: old-widget\nstatus: superseded\nupdated: 2025-01-01\n---\n\nThe fusion-widget protocol. Alpha padding unique to the older file.\n",
        ),
        (
            "z-new.md",
            "---\nname: widget\nstatus: active\nupdated: 2026-10-29\nsupersedes: [old-widget]\n---\n\nThe fusion-widget protocol. Zebra padding unique to the newer file.\n",
        ),
    ]);
    let hits = search(
        &tree.config,
        "fusion-widget",
        &Filters {
            status: Some("any".into()),
            ..Filters::default()
        },
    )
    .unwrap()
    .hits;
    let ranked = paths(&hits);
    let newer = ranked.iter().position(|p| p.ends_with("z-new.md"));
    let older = ranked.iter().position(|p| p.ends_with("a-old.md"));
    assert!(
        newer.is_some() && older.is_some() && newer < older,
        "{ranked:?}"
    );
}

#[test]
fn near_identical_chunks_from_different_docs_do_not_both_appear_in_the_top_5() {
    let tree = notes_only(&[
        (
            "twin-a.md",
            "---\ntitle: Twin A\n---\n\nThe zebra-quark handshake procedure in full.\n",
        ),
        (
            "twin-b.md",
            "---\ntitle: Twin B\n---\n\nThe zebra-quark handshake procedure in full.\n",
        ),
    ]);
    let hits = tree.search("zebra-quark");
    let twins = hits
        .iter()
        .take(5)
        .filter(|hit| hit.path.contains("twin-"))
        .count();
    assert!(twins <= 1, "{:?}", paths(&hits));
}

#[test]
fn current_project_boost_ranks_that_project_first() {
    let tree = notes_only(&[
        (
            "projects/tenor/a-tenor.md",
            "---\nproject: tenor\nscope: project\n---\n\nboost-target-term lives here. Alpha padding unique to tenor.\n",
        ),
        (
            "projects/shop/z-shop.md",
            "---\nproject: shop\nscope: project\n---\n\nboost-target-term lives here. Zebra padding unique to shop.\n",
        ),
    ]);
    let hits = search(
        &tree.config,
        "boost-target-term",
        &Filters {
            boost_project: Some("shop".into()),
            ..Filters::default()
        },
    )
    .unwrap()
    .hits;
    assert!(
        paths(&hits)
            .first()
            .is_some_and(|p| p.ends_with("z-shop.md")),
        "{:?}",
        paths(&hits)
    );
}

#[test]
fn a_question_finds_a_chunk_that_holds_only_some_of_its_words() {
    let tree = notes_only(&[
        (
            "dance.md",
            "Gina said contemporary dance is so expressive and graceful.\n",
        ),
        ("garden.md", "A note about planting tomatoes in spring.\n"),
    ]);
    let ranked = paths(&tree.search("What is Gina's favorite style of dance?"));
    assert!(
        ranked
            .first()
            .is_some_and(|path| path.ends_with("dance.md")),
        "{ranked:?}"
    );
}

#[test]
fn a_note_named_for_the_query_ranks_above_notes_that_only_mention_it() {
    let mut files = vec![(
        "global/work/acme.md".to_string(),
        "---\nscope: global\n---\n\n# Acme\n\nThe product I work on.\n".to_string(),
    )];
    // Daily briefings say the words far more often than the note does
    for day in 1..=6 {
        files.push((
            format!("global/journal/2026-10-0{day}-daily-plan.md"),
            format!(
                "---\nscope: global\n---\n\n# Daily plan {day}\n\n{}\n",
                "Acme work today, Acme work tomorrow. ".repeat(20)
            ),
        ));
    }
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let tree = notes_only(&refs);
    let hits = paths(&tree.search("Acme work"));
    assert_eq!(
        hits.first().map(String::as_str),
        Some("vault/global/work/acme.md"),
        "{hits:?}"
    );
}

#[test]
fn today_journal_finds_today_and_not_older_notes_that_say_today() {
    let today = clock::format_day(clock::today());
    let fresh = format!("global/journal/{today}-daily-plan.md");
    let tree = notes_only(&[
        (
            fresh.as_str(),
            "---\nscope: global\n---\n\n# Briefing\n\nSlept well, gym at noon.\n",
        ),
        (
            "global/journal/2025-03-02-daily-plan.md",
            &format!(
                "---\nscope: global\n---\n\n# Briefing\n\n{}\n",
                "today journal today journal. ".repeat(30)
            ),
        ),
    ]);
    let hits = paths(&tree.search("today journal"));
    assert_eq!(
        hits.first().map(String::as_str),
        Some(format!("vault/{fresh}").as_str()),
        "{hits:?}"
    );
}

#[test]
fn a_note_named_for_one_word_of_a_long_question_stays_out_of_the_title_list() {
    let tree = notes_only(&[
        (
            "projects/shop/readme.md",
            "---\nscope: project\nproject: shop\n---\n\n# shop\n\nThe shop front.\n",
        ),
        (
            "projects/shop/pool.md",
            "---\nscope: project\nproject: shop\n---\n\n# Dispatch pool\n\nWhen the pool limit shrinks, the semaphore keeps the permits already taken.\n",
        ),
    ]);
    let conn = sqlite::reader(&tree.config.index_db()).unwrap();
    let filter = RankFilter {
        sql: filter_sql(&Filters::default(), &Access::all()),
        narrow: false,
    };
    let titles = |query: &str| -> Vec<i64> {
        titled(&conn, Db::Index, query, &filter, 10)
            .unwrap()
            .into_iter()
            .map(|(_, cand)| cand.doc_id)
            .collect()
    };
    assert_eq!(
        titles("what happens to the semaphore permits when the shop dispatch pool limit shrinks")
            .len(),
        0
    );
    assert_eq!(titles("shop").len(), 1);
}

#[test]
fn a_note_named_for_the_query_keeps_its_place_above_a_daily_note_with_a_body_match() {
    // "garden setup": doc 1 is `garden-setup.md`, title rank 1, with a weak body chunk.
    // Doc 2 is a daily note, title rank 5 on one word, with a better body chunk
    let mut title: Vec<Candidate> = vec![cand(10, 1)];
    title.extend((200..203).map(|n| cand(n, n)));
    title.push(cand(20, 2));
    let mut words: Vec<Candidate> = (100..148).map(|n| cand(n, n)).collect();
    words.insert(18, cand(25, 2));
    words.push(cand(15, 1));
    let best = fuse(&[(1.0, words), (TITLE_WEIGHT, title)]);
    let (named, chunk) = best[&(Db::Index, 1)];
    assert_eq!(chunk, 10);
    assert!((named - TITLE_WEIGHT / 61.0).abs() < 1e-12, "{named}");
    let (daily, chunk) = best[&(Db::Index, 2)];
    assert_eq!(chunk, 20);
    assert!((daily - TITLE_WEIGHT / 65.0).abs() < 1e-12, "{daily}");
    assert!(
        named > daily,
        "the title and body votes of the daily note were summed"
    );
}

#[test]
fn equal_chunks_of_a_doc_and_equal_hits_order_by_a_key_and_not_by_the_map() {
    // Chunks 7 and 3 of doc 1 each lead one list, an exact tie
    for lists in [
        [(1.0, vec![cand(7, 1)]), (1.0, vec![cand(3, 1)])],
        [(1.0, vec![cand(3, 1)]), (1.0, vec![cand(7, 1)])],
    ] {
        assert_eq!(fuse(&lists)[&(Db::Index, 1)].1, 3);
    }
    let mut rows = [
        pooled("vault/same.md", 9, ""),
        pooled("vault/same.md", 4, ""),
        pooled("vault/a.md", 12, ""),
    ];
    rows.sort_by(final_order);
    let order: Vec<i64> = rows.iter().map(|row| row.chunk_id).collect();
    assert_eq!(order, [12, 4, 9]);
}

#[test]
fn portuguese_stopwords_and_accents_fold_outside_the_index() {
    assert_eq!(fold("Decisão SOBRE o Açaí"), "decisao sobre o acai");
    assert_eq!(fold("reunia\u{303}o"), "reuniao");
    let wanted = meaning_words("o que foi decidido sobre o acme");
    assert_eq!(
        wanted,
        HashSet::from(["decidido".to_string(), "acme".to_string()])
    );
    assert!(meaning_words("não está também já são há").is_empty());
    assert_eq!(
        loose_words("o que não foi dito sobre a decisão"),
        "\"dito\" OR \"decisão\""
    );
    let tree = notes_only(&[
        (
            "work/decisao.md",
            "---\nscope: global\n---\n\n# Notas\n\nO que ficou combinado.\n",
        ),
        (
            "work/reunião.md",
            "---\nscope: global\ntitle: Reunião\n---\n\nQuem veio.\n",
        ),
        (
            "work/acme.md",
            "---\nscope: global\n---\n\n# Acme\n\nTrabalho.\n",
        ),
    ]);
    let conn = sqlite::reader(&tree.config.index_db()).unwrap();
    let filter = RankFilter {
        sql: filter_sql(&Filters::default(), &Access::all()),
        narrow: false,
    };
    let titles = |query: &str| -> Vec<String> {
        titled(&conn, Db::Index, query, &filter, 10)
            .unwrap()
            .into_iter()
            .map(|(_, cand)| {
                conn.query_row("SELECT path FROM docs WHERE id = ?", [cand.doc_id], |row| {
                    row.get(0)
                })
                .unwrap()
            })
            .collect()
    };
    assert_eq!(titles("decisão"), ["vault/work/decisao.md"]);
    assert_eq!(titles("reuniao"), ["vault/work/reunião.md"]);
    assert_eq!(titles("REUNIÃO"), ["vault/work/reunião.md"]);
    // "sobre" was an uncommon word, so the note's name held 1 of 3 and failed the half rule
    assert_eq!(
        titles("o que foi decidido sobre o acme"),
        ["vault/work/acme.md"]
    );
}

#[test]
fn the_title_list_orders_plain_queries_as_it_did_before_the_folding() {
    let note = |title: &str, updated: &str| {
        format!("---\nscope: global\ntitle: {title}\nupdated: {updated}\n---\n\nNotes.\n")
    };
    let files = [
        (
            "garden/2026-03-18-garden.md",
            note("2026-03-18 garden", "2026-03-18"),
        ),
        (
            "garden/2026-04-06-garden.md",
            note("2026-04-06 garden", "2026-04-06"),
        ),
        (
            "garden/watchlist.md",
            note("Garden watchlist", "2026-05-02"),
        ),
        (
            "learnings/vegetable-garden-framework.md",
            note("Vegetable garden framework", "2026-04-20"),
        ),
        (
            "learnings/garden-setup.md",
            note("Garden setup", "2026-05-01"),
        ),
        // "sobre" is a stopword now. It still counts in how much of the name a query covers
        (
            "garden/notas-sobre-garden.md",
            note("Notas sobre garden", "2026-04-10"),
        ),
    ];
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, text)| (*path, text.as_str()))
        .collect();
    let tree = notes_only(&files);
    let conn = sqlite::reader(&tree.config.index_db()).unwrap();
    let filter = RankFilter {
        sql: filter_sql(&Filters::default(), &Access::all()),
        narrow: false,
    };
    let titles = |query: &str| -> Vec<String> {
        titled(&conn, Db::Index, query, &filter, 10)
            .unwrap()
            .into_iter()
            .map(|(_, cand)| {
                conn.query_row("SELECT path FROM docs WHERE id = ?", [cand.doc_id], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap()
            })
            .collect()
    };
    // One word of two: the name the word covers most, then the newest. 1/2 for the watchlist
    // and the setup, 1/3 for the framework and the notas, 1/4 for a daily note
    let one_word = [
        "vault/garden/watchlist.md",
        "vault/learnings/garden-setup.md",
        "vault/learnings/vegetable-garden-framework.md",
        "vault/garden/notas-sobre-garden.md",
        "vault/garden/2026-04-06-garden.md",
        "vault/garden/2026-03-18-garden.md",
    ];
    assert_eq!(titles("tomato garden"), one_word);
    // Both words put the setup first, and the rest keep their order
    assert_eq!(
        titles("garden setup"),
        [
            "vault/learnings/garden-setup.md",
            "vault/garden/watchlist.md",
            "vault/learnings/vegetable-garden-framework.md",
            "vault/garden/notas-sobre-garden.md",
            "vault/garden/2026-04-06-garden.md",
            "vault/garden/2026-03-18-garden.md",
        ]
    );
}

#[test]
fn a_hit_carries_the_day_its_doc_was_updated() {
    let tree = notes_only(&[(
        "global/dated.md",
        "---\nscope: global\nupdated: 2026-03-04\n---\n\nzebrafinch nesting notes\n",
    )]);
    let hits = tree.search("zebrafinch");
    assert_eq!(hits[0].date.as_deref(), Some("2026-03-04"));
}

#[test]
fn a_recent_note_ranks_above_an_older_one() {
    let tree = notes_only(&[
        (
            "a-old.md",
            "---\nupdated: 2020-01-01\n---\n\nrecency-target-term in this note. Alpha padding unique to the older file.\n",
        ),
        (
            "z-new.md",
            "---\nupdated: 2026-10-29\n---\n\nrecency-target-term in this note. Zebra padding unique to the newer file.\n",
        ),
    ]);
    let ranked = paths(&tree.search("recency-target-term"));
    let newer = ranked.iter().position(|p| p.ends_with("z-new.md"));
    let older = ranked.iter().position(|p| p.ends_with("a-old.md"));
    assert!(
        newer.is_some() && older.is_some() && newer < older,
        "{ranked:?}"
    );
}

#[test]
fn an_archive_path_ranks_below_a_live_note() {
    let tree = notes_only(&[
        (
            "archive/old.md",
            "---\n---\n\narchive-target-term in this note. Alpha padding unique to the archive file.\n",
        ),
        (
            "z-live.md",
            "---\n---\n\narchive-target-term in this note. Zebra padding unique to the live file.\n",
        ),
    ]);
    let ranked = paths(&tree.search("archive-target-term"));
    let live = ranked.iter().position(|p| p.ends_with("z-live.md"));
    let archived = ranked.iter().position(|p| p.contains("/archive/"));
    assert!(
        live.is_some() && archived.is_some() && live < archived,
        "{ranked:?}"
    );
}

#[test]
fn a_well_linked_note_ranks_above_an_unlinked_one_with_the_same_text() {
    let tree = notes_only(&[
        (
            "a-orphan.md",
            "---\n---\n\npagerank-target-term in this note. Alpha padding unique to the unlinked file.\n",
        ),
        (
            "z-hub.md",
            "---\n---\n\npagerank-target-term in this note. Zebra padding unique to the linked file.\n",
        ),
        ("linker-1.md", "---\n---\n\nSee [[z-hub]].\n"),
        ("linker-2.md", "---\n---\n\nSee [[z-hub]].\n"),
        ("linker-3.md", "---\n---\n\nSee [[z-hub]].\n"),
    ]);
    let ranked = paths(&tree.search("pagerank-target-term"));
    let linked = ranked.iter().position(|p| p.ends_with("z-hub.md"));
    let unlinked = ranked.iter().position(|p| p.ends_with("a-orphan.md"));
    assert!(
        linked.is_some() && unlinked.is_some() && linked < unlinked,
        "{ranked:?}"
    );
}

#[test]
fn drop_near_duplicates_stops_at_the_limit() {
    let rows: Vec<Pooled> = (0..10)
        .map(|i| pooled(&format!("{i}.md"), i, &format!("unique token{i} body")))
        .collect();
    let kept = drop_near_duplicates(rows, &HashMap::new(), 3, &mut Trace::start(Ask::default()));
    assert_eq!(
        kept.iter().map(|row| row.path.as_str()).collect::<Vec<_>>(),
        ["0.md", "1.md", "2.md"]
    );
}

#[test]
fn cosine_drops_near_duplicate_chunks() {
    let same = vec![10i8; 8];
    let mut other = vec![0i8; 8];
    other[0] = 10;
    other[1] = -10;
    let rows = vec![
        pooled("a.md", 1, "alpha padding unique words here"),
        pooled("b.md", 2, "omega completely different vocabulary"),
        pooled("c.md", 3, "other body"),
    ];
    let vectors = HashMap::from([
        ((Db::Index, 1), same.clone()),
        ((Db::Index, 2), same),
        ((Db::Index, 3), other),
    ]);
    let kept = drop_near_duplicates(rows, &vectors, 5, &mut Trace::start(Ask::default()));
    assert_eq!(
        kept.iter().map(|row| row.path.as_str()).collect::<Vec<_>>(),
        ["a.md", "c.md"]
    );
}

#[test]
fn a_kept_session_counts_the_same_title_reruns_folded_into_it() {
    let same = vec![10i8; 8];
    let session = |path: &str, id: i64, title: &str| {
        let mut row = pooled(path, id, "the kettle moved to port 8080");
        row.title = title.into();
        row
    };
    let rows = vec![
        session("sessions/claude/2026-10/a.md", 1, "Move the kettle"),
        session("sessions/claude/2026-10/b.md", 2, "Move the kettle"),
        session("sessions/codex/2026-10/c.md", 3, "Move the kettle"),
        // A near-duplicate with another title, and a note with the same title, are no reruns
        session("sessions/claude/2026-10/d.md", 4, "Paint the shed"),
        session("vault/kettle.md", 5, "Move the kettle"),
    ];
    let vectors = (1..=5)
        .map(|id| ((Db::Index, id), same.clone()))
        .collect::<HashMap<_, _>>();
    let kept = drop_near_duplicates(rows, &vectors, 5, &mut Trace::start(Ask::default()));
    assert_eq!(
        kept.iter()
            .map(|row| (row.path.as_str(), row.reruns))
            .collect::<Vec<_>>(),
        [("sessions/claude/2026-10/a.md", 2)]
    );
}

#[test]
fn a_search_near_the_rerank_deadline_gives_the_reranker_only_what_is_left() {
    let tree = notes_only(&[
        ("a.md", "---\n---\n\nnear-deadline-term in a. Alpha.\n"),
        ("b.md", "---\n---\n\nnear-deadline-term in b. Bravo.\n"),
    ]);
    // Within the reranker's own budget, but past the 20 ms the search has left
    let writer = writer_with(
        &tree,
        Box::new(SlowReranker::new(Duration::from_millis(200))),
        None,
    );
    SPENT.with(|spent| spent.set(RERANK_ENDS.saturating_sub(Duration::from_millis(20))));
    let started = Instant::now();
    let late = search_with(
        &tree.config,
        &writer,
        "near-deadline-term",
        &Filters::default(),
        &Access::all(),
    );
    SPENT.with(|spent| spent.set(Duration::ZERO));
    assert!(started.elapsed() < NO_WAIT);
    assert!(!late.unwrap().reranked);
}

#[test]
fn a_search_past_the_rerank_deadline_skips_the_reranker() {
    let tree = notes_only(&[
        ("a.md", "---\n---\n\ndeadline-probe-term in a. Alpha.\n"),
        ("b.md", "---\n---\n\ndeadline-probe-term in b. Bravo.\n"),
    ]);
    let calls = Arc::new(AtomicUsize::new(0));
    let writer = writer_with(
        &tree,
        Box::new(CountingReranker {
            calls: Arc::clone(&calls),
        }),
        None,
    );
    let run = || {
        search_with(
            &tree.config,
            &writer,
            "deadline-probe-term",
            &Filters::default(),
            &Access::all(),
        )
        .unwrap()
    };
    assert!(run().reranked);
    SPENT.with(|spent| spent.set(RERANK_ENDS));
    let late = run();
    SPENT.with(|spent| spent.set(Duration::ZERO));
    assert!(!late.reranked);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn ranking_reads_only_the_best_rows_and_snippets_only_the_hits() {
    let (_dir, config) = empty_config();
    let writer = bare_writer(&config);
    let texts = (0..20_000)
        .map(|i| format!("needle filler{i} {}", "pad ".repeat(i % 7)))
        .collect();
    upsert_chunks(&writer, "vault/big.md", "active", texts);
    FILTERED.with(|n| n.set(0));
    JOINED.with(|n| n.set(0));
    SNIPPETS.with(|n| n.set(0));
    let filters = Filters {
        limit: 10,
        rerank: false,
        ..Filters::default()
    };
    let hits = search_with(&config, &writer, "needle", &filters, &Access::all())
        .unwrap()
        .hits;
    assert!(!hits.is_empty());
    assert!(hits.iter().all(|hit| hit.snippet.contains('[')));
    let depth = (filters.limit * 5).max(50);
    let read = FILTERED.with(Cell::get);
    assert!(
        read > 0 && read <= depth * OVERFETCH,
        "the rank query read {read} chunks"
    );
    assert_eq!(JOINED.with(Cell::get), 0, "the join over every match ran");
    let shown = SNIPPETS.with(Cell::get);
    assert!(shown > 0 && shown <= filters.limit, "{shown} snippets");
}

#[test]
fn ranking_falls_back_to_the_join_when_the_best_rows_fail_the_filter() {
    let (_dir, config) = empty_config();
    let writer = bare_writer(&config);
    // Short chunks outrank the long ones, and the archived note holds more than depth * 4 of them
    upsert_chunks(
        &writer,
        "vault/old.md",
        "archived",
        vec!["needle".to_string(); 300],
    );
    upsert_chunks(
        &writer,
        "vault/live.md",
        "active",
        vec![format!("needle {}", "pad ".repeat(60)); 3],
    );
    let hits = search_with(
        &config,
        &writer,
        "needle",
        &Filters {
            rerank: false,
            ..Filters::default()
        },
        &Access::all(),
    )
    .unwrap()
    .hits;
    assert_eq!(paths(&hits), ["vault/live.md"]);
}

#[test]
fn a_narrow_grant_ranks_with_one_path() {
    let (_dir, config) = empty_config();
    let writer = bare_writer(&config);
    let texts = (0..2_000)
        .map(|i| format!("needle filler{i} {}", "pad ".repeat(i % 7)))
        .collect();
    upsert_chunks(&writer, "vault/big.md", "active", texts);
    let filters = Filters {
        limit: 10,
        rerank: false,
        project: Some("nothing".into()),
        ..Filters::default()
    };
    assert!(vector::narrows(&filters, &Access::all()));
    FILTERED.with(|n| n.set(0));
    JOINED.with(|n| n.set(0));
    search_with(&config, &writer, "needle", &filters, &Access::all()).unwrap();
    assert_eq!(FILTERED.with(Cell::get), 0, "the overfetch ran");
    assert!(JOINED.with(Cell::get) > 0, "the join did not run");
}

#[test]
fn a_rerank_that_times_out_returns_rrf_order_and_the_flag() {
    let tree = notes_only(&[
        (
            "a.md",
            "---\n---\n\ntimeout-probe-term in this note. Alpha padding.\n",
        ),
        (
            "b.md",
            "---\n---\n\ntimeout-probe-term in this note. Bravo padding.\n",
        ),
    ]);
    let skipped = search(
        &tree.config,
        "timeout-probe-term",
        &Filters {
            rerank: false,
            ..Filters::default()
        },
    )
    .unwrap();
    let writer = writer_with(&tree, Box::new(SlowReranker::new(BLOCKED)), None);
    let start = Instant::now();
    let timed = search_with(
        &tree.config,
        &writer,
        "timeout-probe-term",
        &Filters::default(),
        &Access::all(),
    )
    .unwrap();
    assert!(start.elapsed() < NO_WAIT, "{:?}", start.elapsed());
    assert!(!timed.reranked);
    assert_eq!(paths(&timed.hits), paths(&skipped.hits));
    // A plain drop waits for the reranker to finish its 30 s score
    assert!(writer.shutdown(NO_WAIT));
}

#[test]
fn rerank_false_and_training_skip_the_model() {
    let tree = notes_only(&[
        (
            "a.md",
            "---\n---\n\nskip-probe-term in this note. Alpha padding.\n",
        ),
        (
            "b.md",
            "---\n---\n\nskip-probe-term in this note. Bravo padding.\n",
        ),
    ]);
    let calls = Arc::new(AtomicUsize::new(0));
    let writer = writer_with(
        &tree,
        Box::new(CountingReranker {
            calls: Arc::clone(&calls),
        }),
        None,
    );
    let off = search_with(
        &tree.config,
        &writer,
        "skip-probe-term",
        &Filters {
            rerank: false,
            ..Filters::default()
        },
        &Access::all(),
    )
    .unwrap();
    assert!(!off.reranked);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let gpu_dir = tempfile::tempdir().unwrap();
    let fake = Fake::new(gpu_dir.path(), 5412);
    let lock = gpu_dir.path().join("ml.lock");
    fs::write(&lock, "").unwrap();
    let job = File::open(&lock).unwrap();
    job.lock().unwrap();
    drop(writer);
    let writer = writer_with(
        &tree,
        Box::new(CountingReranker {
            calls: Arc::clone(&calls),
        }),
        Some(
            fake.probe(Duration::ZERO)
                .with_yield_lock(&lock, Duration::ZERO),
        ),
    );
    let training = search_with(
        &tree.config,
        &writer,
        "skip-probe-term",
        &Filters::default(),
        &Access::all(),
    )
    .unwrap();
    assert!(!training.reranked);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn blend_can_raise_a_lower_hit_without_unseating_the_top() {
    let tree = notes_only(&[
        ("a.md", "---\n---\n\nblend-probe-term unique-a padding.\n"),
        ("b.md", "---\n---\n\nblend-probe-term unique-b padding.\n"),
        ("c.md", "---\n---\n\nblend-probe-term unique-c padding.\n"),
        ("d.md", "---\n---\n\nblend-probe-term unique-d padding.\n"),
        ("e.md", "---\n---\n\nblend-probe-term unique-e padding.\n"),
    ]);
    let writer = writer_with(&tree, Box::new(LastWins), None);
    let result = search_with(
        &tree.config,
        &writer,
        "blend-probe-term",
        &Filters::default(),
        &Access::all(),
    )
    .unwrap();
    assert!(result.reranked);
    let ranked = paths(&result.hits);
    assert_eq!(
        ranked
            .iter()
            .map(|p| p.rsplit('/').next().unwrap())
            .collect::<Vec<_>>(),
        ["a.md", "e.md", "b.md", "c.md", "d.md"],
        "{ranked:?}"
    );
}

#[test]
fn rerank_does_not_lower_recall_at_10() {
    let files: Vec<(String, String)> = (0..12)
        .map(|i| {
            (
                format!("a-{i:02}.md"),
                format!("---\n---\n\nrecall-probe-term unique-{i} padding.\n"),
            )
        })
        .collect();
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, body)| (path.as_str(), body.as_str()))
        .collect();
    let tree = notes_only(&refs);
    let expect = ["vault/a-00.md".to_string()];
    let baseline = search(
        &tree.config,
        "recall-probe-term",
        &Filters {
            rerank: false,
            ..Filters::default()
        },
    )
    .unwrap();
    let writer = writer_with(&tree, Box::new(LastWins), None);
    let reranked = search_with(
        &tree.config,
        &writer,
        "recall-probe-term",
        &Filters::default(),
        &Access::all(),
    )
    .unwrap();
    assert!(reranked.reranked);
    let base_hits: Vec<String> = baseline
        .hits
        .iter()
        .take(10)
        .map(|h| h.path.clone())
        .collect();
    let re_hits: Vec<String> = reranked
        .hits
        .iter()
        .take(10)
        .map(|h| h.path.clone())
        .collect();
    let base_recall = eval::score(&expect, &base_hits).0;
    let re_recall = eval::score(&expect, &re_hits).0;
    assert!(
        re_recall >= base_recall,
        "baseline {base_recall} reranked {re_recall} {re_hits:?}"
    );
    assert_eq!(base_recall, 1.0);
}

#[test]
fn rerank_keeps_the_tail_below_the_top_n() {
    let files: Vec<(String, String)> = (0..30)
        .map(|i| {
            (
                format!("n-{i:02}.md"),
                format!("---\n---\n\ntail-probe-term unique-{i} padding extra-{i} body-{i}.\n"),
            )
        })
        .collect();
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, body)| (path.as_str(), body.as_str()))
        .collect();
    let tree = notes_only(&refs);
    let filters = Filters {
        limit: 30,
        rerank: false,
        ..Filters::default()
    };
    let baseline = search(&tree.config, "tail-probe-term", &filters).unwrap();
    let writer = writer_with(&tree, Box::new(LastWins), None);
    let reranked = search_with(
        &tree.config,
        &writer,
        "tail-probe-term",
        &Filters {
            limit: 30,
            ..Filters::default()
        },
        &Access::all(),
    )
    .unwrap();
    assert_eq!(baseline.hits.len(), 30, "{:?}", paths(&baseline.hits));
    assert_eq!(reranked.hits.len(), 30, "{:?}", paths(&reranked.hits));
    assert!(reranked.reranked);
    let base_paths = paths(&baseline.hits);
    let re_paths = paths(&reranked.hits);
    assert_eq!(&re_paths[20..], &base_paths[20..]);
    assert_eq!(re_paths[1], base_paths[19]);
}

#[test]
fn the_tail_sits_below_the_lowest_blended_score() {
    let mut rows: Vec<Pooled> = [0.8, 0.2, 0.5, 0.4]
        .into_iter()
        .enumerate()
        .map(|(i, score)| {
            let mut row = pooled(&format!("{i}.md"), i64::try_from(i).unwrap(), "text");
            row.score = score;
            row
        })
        .collect();
    shift_tail_below(&mut rows, 2);
    assert!(rows[2].score < 0.2);
    assert!(rows[3].score < 0.2);
    assert!(rows[2].score > rows[3].score);
    assert_eq!(rows[0].score, 0.8);
    assert_eq!(rows[1].score, 0.2);
}
