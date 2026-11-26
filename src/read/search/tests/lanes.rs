use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{fs, thread};

use rusqlite::Connection;

use super::{
    AfterFts, ListTop, NoQuery, Release, Stall, StallAfterQuery, StallHook, Tree, Unstall,
    config_for, embedded, embedding_writer, every_list, hits_read, last_spread, meet, meet_with,
    paths, stuck_writer, traced, upsert_note, wait_for_count, wait_for_vectors, with_switch,
};
use crate::config::Config;
use crate::ml::device::Device;
use crate::ml::embed::HashEmbedder;
use crate::read::search::lanes::{
    LANE_WORDS, LaneSwitch, Spread, Vector, lane_setting, spread_for,
};
use crate::read::search::{LaneSetting, Terms, local_writer, search, search_reader, search_with};
use crate::store::acl::Access;
use crate::store::db::Writer;
use crate::store::filters::Filters;
use crate::store::sqlite::{Reader, open_reader};
use crate::testing::NO_WAIT;
use crate::{
    clock,
    store::{db, sqlite},
    testing,
    text::operators,
};

#[test]
fn the_lists_and_the_vector_lists_run_side_by_side() {
    let (_dir, config, writer) = embedded(&[
        (
            "vault/kayak.md",
            "The sidebyside kayak is red and sits by the paddle shed",
        ),
        ("vault/shed.md", "The shed holds a sidebyside paddle"),
    ]);
    let (meet_all, hits) = with_switch(LaneSwitch::Always, || {
        meet(&config, &writer, "sidebyside kayak", 2)
    });
    // On the search thread the first list waits alone and the vector lists run after it
    assert!(meet_all.started >= 3, "{} lanes", meet_all.started);
    assert!(meet_all.knn_ran, "the vector lists never ran");
    assert_eq!(meet_all.missed, 0, "a list waited alone");
    assert_eq!(paths(&hits)[0], "vault/kayak.md");
    // Under auto a short query's one list thread and a long query's lanes both meet the vector lists
    for (query, lanes, mode) in [
        ("sidebyside kayak", 1, "sequential"),
        (
            "where does the red sidebyside kayak sit by the paddle shed",
            2,
            "lanes",
        ),
    ] {
        let (met, hits) = with_switch(LaneSwitch::Auto, || meet(&config, &writer, query, lanes));
        assert_eq!(last_spread().mode, mode, "{query}");
        assert!(met.knn_ran, "the vector lists never ran for {query}");
        assert_eq!(met.missed, 0, "a list of {query} waited alone");
        assert_eq!(paths(&hits)[0], "vault/kayak.md", "{query}");
    }
    // The lists wait for the vector lists, so the `vectors` stage holds none of their time
    let (met, found) = with_switch(LaneSwitch::Always, || {
        meet_with(&config, &writer, "sidebyside kayak", 2, &traced())
    });
    assert!(met.knn_ran, "the vector lists never ran");
    assert_eq!(met.missed, 0, "a list waited alone");
    let record = found.trace.expect("the search was traced");
    assert!(record.vector_lists_us > Some(0), "{:?}", record.ms);
    assert!(!record.ms.contains_key("vector_lists"), "{:?}", record.ms);
    let health = writer.jobs().searches();
    assert!(health.vector_lists.contains_key("p50"), "{health:?}");
    assert!(health.vector_lists.contains_key("p95"), "{health:?}");
    assert!(!health.p50.contains_key("vector_lists"), "{health:?}");
}

#[test]
fn lists_on_threads_of_their_own_rank_as_they_did_one_after_another() {
    let tree = every_list();
    let run = |switch: LaneSwitch, query: &str| {
        let found = with_switch(switch, || search(&tree.config, query, &traced()).unwrap());
        let record = found.trace.clone().unwrap();
        assert_eq!(record.lanes, last_spread());
        let lists: Vec<ListTop> = record
            .lists
            .iter()
            .map(|list| {
                let top = list.top.iter().map(|row| (row.path.clone(), row.chunk));
                (list.name.clone(), list.rows, top.collect())
            })
            .collect();
        let fused: Vec<(String, i64)> = record
            .fused
            .iter()
            .map(|doc| (doc.path.clone(), doc.chunk))
            .collect();
        ((hits_read(&found), lists, fused), record.lanes.mode)
    };
    // Three meaning words run one after another under auto, and five run in lanes
    for (query, auto) in [
        ("red kayak kayak_paddle", "sequential"),
        (
            "the red kayak and the kayak_paddle live in the shed",
            "lanes",
        ),
    ] {
        let (alone, mode) = run(LaneSwitch::Inline, query);
        assert_eq!(mode, "inline");
        for (switch, expect) in [
            (LaneSwitch::Always, "lanes"),
            (LaneSwitch::Never, "sequential"),
            (LaneSwitch::Auto, auto),
        ] {
            let (beside, mode) = run(switch, query);
            assert_eq!(mode, expect, "{query} under {switch:?}");
            assert_eq!(beside, alone, "{query} under {switch:?}");
        }
        // The query reaches both files and most lists
        let (hits, lists, _) = &alone;
        let ran: Vec<&str> = lists
            .iter()
            .filter(|(_, rows, _)| *rows > 0)
            .map(|(name, _, _)| name.as_str())
            .collect();
        for name in [
            "notes",
            "sessions",
            "trigram",
            "ident_notes",
            "ident_sessions",
        ] {
            assert!(
                ran.contains(&name),
                "{name} has no rows for {query}: {lists:?}"
            );
        }
        assert!(
            hits.iter()
                .any(|(path, _, _)| path == "vault/personal/trip.md"),
            "{hits:?}"
        );
        assert!(
            hits.iter()
                .any(|(path, _, _)| path.starts_with("sessions/")),
            "{hits:?}"
        );
    }
}

#[test]
fn twenty_searches_on_one_thread_open_each_connection_once() {
    let tree = Tree::new();
    let (index, personal) = (tree.config.index_db(), tree.config.personal_db());
    let opens = || {
        (
            testing::reader_opens(&index),
            testing::reader_opens(&personal),
        )
    };
    let before = opens();
    let search = || {
        let hits = search_reader(&tree.config, "café", &Filters::default()).unwrap();
        assert!(!hits.hits.is_empty());
    };
    search();
    let first = opens();
    // The main connection of each file and one for the thread that runs a short query's lists
    assert_eq!((first.0 - before.0, first.1 - before.1), (2, 2));
    for _ in 0..19 {
        search();
    }
    assert_eq!(opens(), first, "a later search opened a connection");
}

#[test]
fn a_second_search_on_one_thread_prepares_no_statement() {
    let tree = Tree::new();
    let index = tree.config.index_db();
    let run = || {
        let hits = with_switch(LaneSwitch::Always, || {
            search_reader(&tree.config, "café", &Filters::default())
        })
        .unwrap();
        assert!(!hits.hits.is_empty());
        // The main connection, then one for each lane, as the search takes them
        let readers: Vec<Reader> = (0..4).map(|_| sqlite::reader(&index).unwrap()).collect();
        let live: Vec<Vec<usize>> = readers
            .iter()
            .map(|conn| sqlite::live_statements(conn))
            .collect();
        // Given back in reverse, so the next search takes each for the same lists
        readers.into_iter().rev().for_each(drop);
        live
    };
    let first = run();
    assert!(
        first.iter().map(Vec::len).sum::<usize>() >= 8,
        "the search caches its statements: {first:?}"
    );
    assert_eq!(run(), first, "the second search prepared a statement again");
}

#[test]
fn each_spread_takes_only_the_threads_and_connections_it_needs() {
    let tree = Tree::new();
    let (index, personal) = (tree.config.index_db(), tree.config.personal_db());
    let short = "café";
    let long = "where did i have café and pão de queijo with the shop team";
    // Each file runs its notes, sessions and named lanes, and the search thread holds one connection
    for (switch, query, mode, threads, taken) in [
        (LaneSwitch::Always, short, "lanes", 6, 6),
        (LaneSwitch::Always, long, "lanes", 6, 6),
        (LaneSwitch::Never, short, "sequential", 1, 2),
        (LaneSwitch::Never, long, "sequential", 1, 2),
        (LaneSwitch::Inline, short, "inline", 0, 0),
        (LaneSwitch::Inline, long, "inline", 0, 0),
        (LaneSwitch::Auto, short, "sequential", 1, 2),
        (LaneSwitch::Auto, long, "lanes", 6, 6),
    ] {
        // A thread of its own starts with no warm connection, so it opens each one it takes
        let (lanes, opened) = thread::scope(|scope| {
            scope
                .spawn(|| {
                    let found = with_switch(switch, || {
                        search_reader(&tree.config, query, &Filters::default())
                    });
                    assert!(!found.unwrap().hits.is_empty(), "{query}");
                    let opened = (
                        testing::reader_opens(&index),
                        testing::reader_opens(&personal),
                    );
                    (last_spread(), opened)
                })
                .join()
                .unwrap()
        });
        let case = format!("{query} under {switch:?}");
        assert_eq!(lanes.mode, mode, "{case}");
        assert_eq!(
            (lanes.threads, lanes.connections),
            (threads, taken),
            "{case}"
        );
        // `search_reader` checks both files first, and gives that connection back before the search takes it
        let per_file = u64::try_from(1 + taken / 2).unwrap();
        assert_eq!(opened, (per_file, per_file), "{case}");
    }
}

#[test]
fn a_replaced_index_file_is_opened_again() {
    let tree = Tree::new();
    let index = tree.config.index_db();
    search_reader(&tree.config, "café", &Filters::default()).unwrap();
    let warm = testing::reader_opens(&index);
    search_reader(&tree.config, "café", &Filters::default()).unwrap();
    assert_eq!(testing::reader_opens(&index), warm);

    let copy = index.with_extension("db.new");
    fs::copy(&index, &copy).unwrap();
    fs::rename(&copy, &index).unwrap();
    let hits = search_reader(&tree.config, "café", &Filters::default()).unwrap();
    assert!(!hits.hits.is_empty());
    // The vector store reloads from the new file with its own connection too
    assert!(testing::reader_opens(&index) > warm);
    let again = testing::reader_opens(&index);
    search_reader(&tree.config, "café", &Filters::default()).unwrap();
    assert_eq!(testing::reader_opens(&index), again);
}

#[test]
fn every_query_is_logged() {
    let tree = Tree::new();
    search(
        &tree.config,
        "café",
        &Filters {
            project: Some("shop".into()),
            ..Filters::default()
        },
    )
    .unwrap();
    let conn = open_reader(&tree.config.index_db()).unwrap();
    let (query, args, hits): (String, String, i64) = conn
        .query_row(
            "SELECT query, args, hit_count FROM queries ORDER BY id DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(query, "café");
    assert_eq!(args, r#"{"project":"shop","limit":10}"#);
    assert_eq!(hits, 1);
}

#[test]
fn each_search_adds_its_stage_times_to_health() {
    let tree = Tree::new();
    let writer = local_writer(&tree.config).unwrap();
    for _ in 0..2 {
        search_with(
            &tree.config,
            &writer,
            "café",
            &Filters::default(),
            &Access::all(),
        )
        .unwrap();
    }
    let searches = writer.jobs().searches();
    assert_eq!(searches.count, 2);
    assert_eq!(
        searches.ms.keys().copied().collect::<Vec<_>>(),
        [
            "fts",
            "fusion",
            "query_vector",
            "render",
            "rerank",
            "vectors"
        ]
    );
}

#[test]
fn long_questions_run_in_lanes_and_short_queries_one_after_another() {
    let spread = |setting: LaneSetting, query: &str, vector: &Vector| {
        let ops = operators::parse(query);
        let rank = if ops.is_plain() {
            query.to_string()
        } else {
            ops.plain()
        };
        let terms = Terms {
            raw: query,
            rank: &rank,
            word: "",
            loose: "",
            tri: "",
            ops: &ops,
        };
        spread_for(setting, &terms, vector)
    };
    let with = |switch: LaneSwitch, words: usize| LaneSetting { switch, words };
    let auto = with(LaneSwitch::Auto, LANE_WORDS);
    assert_eq!(lane_setting(), auto);
    assert_eq!(LANE_WORDS, 4, "the table below is for four words");
    let (lanes, sequential) = (Spread::Lanes, Spread::Sequential);
    for (query, expect) in [
        ("café", sequential),
        ("brain deploy", sequential),
        // Stopwords are not meaning words, and a plural is its singular
        ("what is the brain deploy", sequential),
        ("the and of is", sequential),
        ("kayak kayaks kayak", sequential),
        ("brain deploy server", sequential),
        // The bound itself
        ("brain deploy gpu server", lanes),
        ("src/search.rs lanes", lanes),
        (
            "what did we decide about the reranker timeout on the gpu server",
            lanes,
        ),
        ("How did Caroline feel about the LGBTQ support group", lanes),
        // A line, section or task check ranks 2,000 rows a list
        ("line:(buy milk)", lanes),
        ("kayak -canoe", lanes),
    ] {
        assert_eq!(spread(auto, query, &Vector::Beside), expect, "{query}");
    }
    // With no vector coming nothing runs beside the lists, and a long query still runs in lanes
    assert_eq!(spread(auto, "café", &Vector::NotAsked), Spread::Inline);
    let (short, long) = ("brain deploy", "brain deploy gpu server");
    assert_eq!(spread(auto, long, &Vector::NotAsked), lanes);
    // The other ways, which only the tests choose, ignore the length of the query
    for (switch, short_is, long_is) in [
        (LaneSwitch::Always, lanes, lanes),
        (LaneSwitch::Never, sequential, sequential),
        (LaneSwitch::Inline, Spread::Inline, Spread::Inline),
    ] {
        let setting = with(switch, LANE_WORDS);
        assert_eq!(
            spread(setting, short, &Vector::Beside),
            short_is,
            "{switch:?}"
        );
        assert_eq!(
            spread(setting, long, &Vector::Beside),
            long_is,
            "{switch:?}"
        );
    }
    // The bound decides where lanes start
    assert_eq!(
        spread(with(LaneSwitch::Auto, 2), short, &Vector::Beside),
        lanes
    );
    assert_eq!(
        spread(with(LaneSwitch::Auto, 5), long, &Vector::Beside),
        sequential
    );
}

#[test]
fn a_search_that_lost_its_vectors_is_counted_as_keyword_only() {
    let search = |config: &Config, writer: &Writer| {
        search_with(
            config,
            writer,
            "backlogprobe",
            &Filters::default(),
            &Access::all(),
        )
        .unwrap()
        .hits
        .len()
    };
    let (_dir, config, writer) = embedded(&[("vault/slow.md", "backlogprobe lives here")]);
    assert_eq!(search(&config, &writer), 1);
    assert_eq!(writer.jobs().searches().keyword_only, 0);

    let embedder = HashEmbedder::new("test-model", 16, Device::Cpu);
    let (_dir, config, writer) = embedding_writer(Box::new(NoQuery(embedder)));
    assert!(writer.has_embedder());
    assert_eq!(search(&config, &writer), 1);
    assert_eq!(search(&config, &writer), 1);
    assert_eq!(writer.jobs().searches().keyword_only, 2);
    assert_eq!(writer.jobs().searches().count, 2);
}

#[test]
fn a_stuck_query_embed_falls_back_to_keywords() {
    let release = Arc::new(AtomicBool::new(false));
    let (_dir, config, writer) = stuck_writer(&release);
    let _release = Release(Arc::clone(&release));
    let started = Instant::now();
    let response = search_with(
        &config,
        &writer,
        "backlogprobe",
        &Filters::default(),
        &Access::all(),
    )
    .unwrap();
    assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
    assert_eq!(response.vectors.as_deref(), Some("skipped"));
    assert_eq!(paths(&response.hits), vec!["vault/slow.md"]);
    let (jobs, _) = writer.jobs().snapshot(clock::now_secs());
    assert_eq!(jobs["embed"].fallbacks, 1);
}

/// The query embed queued behind every write and embed group, so a search during ingest ran on keywords
#[test]
fn a_search_gets_its_query_vector_while_the_writer_is_blocked_with_an_embed_group_queued() {
    let release = Arc::new(AtomicBool::new(false));
    let (_dir, config, writer) = stuck_writer(&Arc::new(AtomicBool::new(true)));
    let _release = Release(Arc::clone(&release));
    writer
        .apply_nowait(Box::new(Stall(Arc::clone(&release))))
        .unwrap();
    // This note's chunk is the next embed group, and it waits behind the stall
    let queued = writer.clone();
    let ingest = thread::spawn(move || {
        upsert_note(&queued, "vault/queued.md", "queued behind the stall");
    });

    let started = Instant::now();
    let response = search_with(
        &config,
        &writer,
        "backlogprobe",
        &Filters::default(),
        &Access::all(),
    )
    .unwrap();
    assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
    assert_eq!(response.vectors, None);
    let (jobs, _) = writer.jobs().snapshot(clock::now_secs());
    assert_eq!(jobs["embed"].fallbacks, 0);
    release.store(true, Ordering::SeqCst);
    ingest.join().unwrap();
}

/// Full-text began only once the query embed came back or gave up
#[test]
fn full_text_starts_before_the_query_vector_arrives() {
    let saw = Arc::new(AtomicBool::new(false));
    let (_dir, config, writer) = embedding_writer(Box::new(AfterFts {
        inner: HashEmbedder::new("test-model", 16, Device::Cpu),
        saw: Arc::clone(&saw),
    }));
    let response = search_with(
        &config,
        &writer,
        "ftsfirstprobe",
        &Filters::default(),
        &Access::all(),
    )
    .unwrap();
    assert!(saw.load(Ordering::SeqCst), "full-text never started");
    assert_eq!(response.vectors, None);
}

#[test]
fn a_query_vector_that_came_late_serves_the_next_search_of_that_query() {
    let release = Arc::new(AtomicBool::new(false));
    let (_dir, config, writer) = stuck_writer(&release);
    let _release = Release(Arc::clone(&release));
    let search = || {
        search_with(
            &config,
            &writer,
            "backlogprobe",
            &Filters::default(),
            &Access::all(),
        )
        .unwrap()
    };
    assert_eq!(search().vectors.as_deref(), Some("skipped"));
    release.store(true, Ordering::SeqCst);
    let start = Instant::now();
    while !writer.has_query_vector("backlogprobe") {
        assert!(start.elapsed() < NO_WAIT, "never cached");
        thread::sleep(Duration::from_millis(10));
    }
    release.store(false, Ordering::SeqCst);
    let started = Instant::now();
    let response = search();
    assert!(started.elapsed() < NO_WAIT);
    assert_eq!(response.vectors, None);
    assert_eq!(paths(&response.hits), vec!["vault/slow.md"]);
}

#[test]
fn a_filter_that_skips_the_newest_matches_still_finds_older_ones() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    for path in [&data, &vault, &notes] {
        fs::create_dir_all(path).unwrap();
    }
    let config = config_for(&vault, &notes, &data);
    for path in [config.index_db(), config.personal_db()] {
        db::migrate(&Connection::open(path).unwrap()).unwrap();
    }
    let conn = Connection::open(config.index_db()).unwrap();
    conn.execute_batch(
        "BEGIN;
         INSERT INTO docs (id, path, hash, type, scope) VALUES
             (1, 'vault/old.md', 'h', 'note', 'global'),
             (2, 'vault/new.md', 'h', 'note', 'project');
         INSERT INTO chunks (doc_id, ordinal, text) VALUES (1, 0, 'alpha in the old note');
         COMMIT;",
    )
    .unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    for ordinal in 0..8192_i64 {
        tx.execute(
            "INSERT INTO chunks (doc_id, ordinal, text) VALUES (2, ?1, 'alpha alpha')",
            [ordinal],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    let filters = Filters {
        scope: Some("global".into()),
        ..Filters::default()
    };
    let hits = search_reader(&config, "alpha", &filters).unwrap().hits;
    assert_eq!(paths(&hits), vec!["vault/old.md"]);
}

#[test]
fn notes_behind_ninety_thousand_newer_session_chunks_still_rank() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    for path in [&data, &vault, &notes] {
        fs::create_dir_all(path).unwrap();
    }
    let config = config_for(&vault, &notes, &data);
    for path in [config.index_db(), config.personal_db()] {
        db::migrate(&Connection::open(path).unwrap()).unwrap();
    }
    let conn = Connection::open(config.index_db()).unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    for note in 1..=3 {
        tx.execute(
            "INSERT INTO docs (id, path, hash, type, scope) VALUES (?1, ?2, 'h', 'note', 'global')",
            rusqlite::params![note, format!("vault/n{note}.md")],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO chunks (doc_id, ordinal, text) VALUES (?1, 0, ?2)",
            rusqlite::params![note, format!("alpha in note{note} about topic{note}")],
        )
        .unwrap();
    }
    // Production holds 90k session chunks
    let mut insert = tx
        .prepare("INSERT INTO chunks (doc_id, ordinal, text) VALUES (?1, ?2, ?3)")
        .unwrap();
    for session in 0..30 {
        let id = 10 + session;
        tx.execute(
            "INSERT INTO docs (id, path, hash, type, scope, project)
             VALUES (?1, ?2, 'h', 'session', 'project', 'p')",
            rusqlite::params![id, format!("sessions/claude/s{session}.md")],
        )
        .unwrap();
        let text = format!("alpha alpha session{session}");
        for ordinal in 0..3000 {
            insert
                .execute(rusqlite::params![id, ordinal, text])
                .unwrap();
        }
    }
    drop(insert);
    tx.commit().unwrap();
    let filters = Filters {
        limit: 20,
        rerank: false,
        evidence: false,
        ..Filters::default()
    };
    let hits = search_reader(&config, "alpha", &filters).unwrap().hits;
    let found = paths(&hits);
    for note in ["vault/n1.md", "vault/n2.md", "vault/n3.md"] {
        assert!(found.iter().any(|path| path == note), "{note} in {found:?}");
    }
}

#[test]
fn a_search_does_not_wait_on_a_busy_writer_to_log_itself() {
    let release = Arc::new(AtomicBool::new(false));
    let hook: StallHook = Arc::new(Mutex::new(None));
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    for path in [&data, &vault, &notes] {
        fs::create_dir_all(path).unwrap();
    }
    let config = config_for(&vault, &notes, &data);
    let embedder = StallAfterQuery {
        inner: HashEmbedder::new("test-model", 16, Device::Cpu),
        hook: Arc::clone(&hook),
    };
    let writer = Writer::spawn_with(
        &config.index_db(),
        &config.personal_db(),
        Some(Box::new(embedder)),
        None,
        None,
    )
    .unwrap();
    let _unstall = Unstall(Arc::clone(&release), Arc::clone(&hook));
    upsert_note(&writer, "vault/slow.md", "logprobe lives in this note");
    wait_for_vectors(&config.index_db(), 1);
    *hook.lock().unwrap() = Some((writer.clone(), Arc::clone(&release)));

    let started = Instant::now();
    let response = search_with(
        &config,
        &writer,
        "logprobe",
        &Filters::default(),
        &Access::all(),
    )
    .unwrap();
    assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
    assert_eq!(response.vectors, None);
    assert_eq!(paths(&response.hits), vec!["vault/slow.md"]);
    wait_for_count(&config.index_db(), "SELECT COUNT(*) FROM queries", 0);

    release.store(true, Ordering::SeqCst);
    wait_for_count(&config.index_db(), "SELECT COUNT(*) FROM queries", 1);
}

#[test]
fn a_fast_query_embed_still_uses_vectors() {
    let release = Arc::new(AtomicBool::new(true));
    let (_dir, config, writer) = stuck_writer(&release);
    let response = search_with(
        &config,
        &writer,
        "backlogprobe",
        &Filters::default(),
        &Access::all(),
    )
    .unwrap();
    assert_eq!(response.vectors, None);
    assert_eq!(paths(&response.hits), vec!["vault/slow.md"]);
    let (jobs, _) = writer.jobs().snapshot(clock::now_secs());
    assert_eq!(jobs["embed"].fallbacks, 0);
}

#[test]
fn knn_only_docs_reach_the_fused_list() {
    let (_dir, config, writer) = embedded(&[
        (
            "vault/keyword.md",
            "knn-fusion-probe lives in this note with extra padding words",
        ),
        (
            "vault/vector-only.md",
            "vector-only-chunk uses wholly different vocabulary zeta quark",
        ),
    ]);
    let hits = search_with(
        &config,
        &writer,
        "knn-fusion-probe",
        &Filters::default(),
        &Access::all(),
    )
    .unwrap()
    .hits;
    let ranked = paths(&hits);
    assert!(
        ranked.iter().any(|p| p.ends_with("vector-only.md")),
        "{ranked:?}"
    );
    assert!(
        ranked.iter().any(|p| p.ends_with("keyword.md")),
        "{ranked:?}"
    );
}
