use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use std::{fs, thread};

use super::{
    Release, StuckChunks, config_for, embedded, hits_read, log_lines, notes_only, paths,
    stuck_writer, traced, two_turn_sessions, upsert_note, write,
};
use crate::ml::device::Device;
use crate::ml::embed::HashEmbedder;
use crate::read::search::trace::{self, Laps, Trace};
use crate::read::search::{SearchResponse, TURN_TOKENS, search, search_with};
use crate::store::acl::Access;
use crate::store::db::Writer;
use crate::store::filters::{Ask, Filters, QUERY_VECTOR_WAIT};
use crate::store::jobs::SearchLog;
use crate::store::sqlite::open_reader;
use crate::store::vector::hold;
use crate::testing::{BLOCKED, NO_WAIT};
use crate::{
    store::{db, vector},
    testing,
    text::chunk,
    upkeep::ingest,
};

#[test]
fn a_traced_search_times_each_part_of_its_render() {
    let tree = two_turn_sessions(5);
    let found = search(&tree.config, "kayak red", &traced()).unwrap();
    let record = found.trace.as_ref().unwrap();
    let parts: Vec<&str> = record.render.iter().map(|lap| lap.part.as_str()).collect();
    assert_eq!(
        parts,
        [
            "boosts",
            "chunk_vectors",
            "near_duplicates",
            "fill_snippets",
            "best_turns",
            "hits.session_read",
            "hits.serving",
            "hits.snippet",
            "hits.evidence",
            "hits.build",
            "pick.turns",
            "pick.cut",
            "pick.vectors",
            "pick.choose",
            "trim_budget"
        ]
    );
    // The parts sit inside the render stage, which the trace gives in whole milliseconds
    let us: u64 = record.render.iter().map(|lap| lap.us).sum();
    assert!(
        us / 1000 <= record.ms["render"],
        "{us} us in {:?}",
        record.ms
    );
    assert!(trace::table(record).contains("render us boosts "));

    // With no session among the hits the pick stops after its first pass
    let tree = notes_only(&[("shop/kayak.md", "# Kayak\n\nthe red kayak")]);
    let found = search(&tree.config, "kayak red", &traced()).unwrap();
    let record = found.trace.as_ref().unwrap();
    let parts: Vec<&str> = record.render.iter().map(|lap| lap.part.as_str()).collect();
    assert!(parts.contains(&"pick.turns"), "{parts:?}");
    assert!(!parts.contains(&"pick.cut"), "{parts:?}");

    // A search nobody traces reads no clock for its parts
    let mut laps = Laps::of(&Trace::start_at(Ask::default(), 0));
    laps.lap("boosts");
    assert_eq!(laps.parts(), []);
}

#[test]
fn the_trace_counts_the_turns_the_pick_cut() {
    let tree = two_turn_sessions(5);
    let found = search(&tree.config, "kayak red", &traced()).unwrap();
    let record = found.trace.as_ref().unwrap();
    let scores = record.turn_scores.expect("the pick ran");
    let cut = record.turns_cut.expect("the pick counts its cuts");
    // Each hit keeps its best turn, its snippet, which the pick does not cut again
    let candidates = scores.vector + scores.words;
    let kept = found.hits.len();
    let served: usize = found
        .hits
        .iter()
        .filter_map(|hit| hit.evidence.as_ref())
        .map(|evidence| usize::from(evidence.also.is_some()) + evidence.also_list.len())
        .sum();
    assert!(
        served <= cut && cut <= candidates - kept,
        "{served} served, {cut} cut, {candidates} candidates"
    );
    assert_eq!((served, cut), (5, 5));
    assert!(trace::table(record).contains("pick cut  5 turns"));

    // A search with no session cuts nothing
    let tree = notes_only(&[("shop/kayak.md", "# Kayak\n\nthe red kayak")]);
    let found = search(&tree.config, "kayak red", &traced()).unwrap();
    assert_eq!(found.trace.as_ref().unwrap().turns_cut, Some(0));
}

#[test]
fn a_traced_search_returns_the_same_hits_and_its_trace_matches_the_lists() {
    let (_dir, config, writer) = embedded(&[
        ("vault/kayak.md", "The red kayak is stored in the shed"),
        ("vault/canoe.md", "The canoe and the kayak share one paddle"),
        (
            "vault/bread.md",
            "Sourdough needs flour, water and a starter",
        ),
    ]);
    let all = Access::all();
    let plain = search_with(&config, &writer, "red kayak", &Filters::default(), &all).unwrap();
    let with = search_with(&config, &writer, "red kayak", &traced(), &all).unwrap();
    assert!(plain.trace.is_none(), "a search nobody traces has no trace");
    assert!(!plain.hits.is_empty(), "the fixture has a match");
    assert_eq!(
        hits_read(&plain),
        hits_read(&with),
        "tracing changed the hits"
    );

    let record = with.trace.expect("the caller asked for the trace");
    let names: Vec<&str> = record.lists.iter().map(|list| list.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "notes",
            "sessions",
            "trigram",
            "title",
            "dated",
            "ident_notes",
            "ident_sessions",
            "vector_notes",
            "vector_sessions"
        ]
    );
    let list = |name: &str| {
        record
            .lists
            .iter()
            .find(|list| list.name == name)
            .expect("the list is named")
    };
    assert!(list("notes").rows > 0 && list("notes").why.is_none());
    assert!(list("vector_notes").rows > 0, "{:?}", list("vector_notes"));
    assert!(record.vectors_ran(), "{}", record.vectors);
    assert_eq!(list("ident_notes").why.as_deref(), Some("no identifiers"));
    assert_eq!(
        list("dated").why.as_deref(),
        Some("the query names no period")
    );
    for doc in &record.fused {
        assert!(!doc.lists.is_empty(), "{doc:?} is in no list");
        for (name, vote) in &doc.lists {
            let row = &list(name).top[vote.rank - 1];
            assert_eq!(
                (row.path.as_str(), row.rank),
                (doc.path.as_str(), vote.rank),
                "{name} holds another doc at the rank the trace gives"
            );
        }
    }
    let top = &record.fused[0];
    let sum: f64 = top.lists.values().map(|vote| vote.add).sum();
    assert!(
        (sum - top.score).abs() < 1e-9,
        "the votes of {top:?} do not add up to its fused score"
    );
    let last: Vec<&str> = record.hits.iter().map(|hit| hit.path.as_str()).collect();
    assert_eq!(last, paths(&with.hits));
    assert_eq!(record.boosted.len(), record.fused.len());
    assert!(record.ms.contains_key("fts") && record.ms.contains_key("total"));
}

#[test]
fn a_deeper_trace_ranks_past_the_served_rows_and_keeps_the_hits() {
    let docs: Vec<(String, String)> = (0..120)
        .map(|n| {
            let filler = "the red kayak ".repeat(n % 7 + 1);
            (
                format!("vault/kayak{n}.md"),
                format!("{filler} sits in shed{n} beside paddle{n}"),
            )
        })
        .collect();
    let docs: Vec<(&str, &str)> = docs
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let (_dir, config, writer) = embedded(&docs);
    let all = Access::all();
    let served = traced();
    let mut deep = traced();
    deep.debug.rows = Some(500);
    deep.debug.lists = Some(500);
    let plain = search_with(&config, &writer, "red kayak", &Filters::default(), &all).unwrap();
    let shallow = search_with(&config, &writer, "red kayak", &served, &all).unwrap();
    let deeper = search_with(&config, &writer, "red kayak", &deep, &all).unwrap();
    assert_eq!(
        hits_read(&plain),
        hits_read(&deeper),
        "the deeper lists changed the hits"
    );
    // Rows the list fetched, rows the trace kept, and the paths of its first rows
    let rows = |found: &SearchResponse, name: &str| -> (usize, usize, Vec<String>) {
        let record = found
            .trace
            .as_ref()
            .expect("the caller asked for the trace");
        let list = record
            .lists
            .iter()
            .find(|list| list.name == name)
            .expect("the list is named");
        let top = list.top.iter().take(trace::TOP).map(|row| row.path.clone());
        (list.rows, list.top.len(), top.collect())
    };
    for name in ["notes", "vector_notes"] {
        let (served_rows, served_kept, served_top) = rows(&shallow, name);
        let (deep_rows, deep_kept, deep_top) = rows(&deeper, name);
        assert_eq!((served_rows, served_kept), (50, trace::TOP), "{name}");
        assert_eq!((deep_rows, deep_kept), (120, 120), "{name} with --depth");
        assert_eq!(served_top, deep_top, "{name} ranks its first rows alike");
    }
}

#[test]
fn the_trace_says_why_a_search_went_without_its_vector_lists() {
    let release = Arc::new(AtomicBool::new(false));
    let (_dir, config, writer) = stuck_writer(&release);
    let _release = Release(Arc::clone(&release));
    let found = search_with(&config, &writer, "backlogprobe", &traced(), &Access::all()).unwrap();
    let record = found.trace.expect("the caller asked for the trace");
    assert!(!record.vectors_ran());
    assert_eq!(record.vectors, "query vector late");
    let vectors = record
        .lists
        .iter()
        .find(|list| list.name == "vector_notes")
        .expect("the list is named");
    assert_eq!(
        (vectors.rows, vectors.why.as_deref()),
        (0, Some("query vector late"))
    );
}

/// The store loads on a thread of its own at start, and the trace of a search before the load
/// landed said the vectors ran
#[test]
fn a_search_before_the_vector_store_is_loaded_says_so_in_its_trace() {
    let (dir, config, writer) =
        embedded(&[("vault/kayak.md", "The red kayak is stored in the shed")]);
    let deadline = Instant::now() + Duration::from_secs(60);
    while vector::active_model(&open_reader(&config.index_db()).unwrap())
        .unwrap()
        .is_none()
    {
        assert!(Instant::now() < deadline, "the set never became active");
        thread::sleep(Duration::from_millis(10));
    }
    drop(writer);
    // A copy is a file no writer has opened, so its vectors are not in memory
    let data = dir.path().join("copy");
    fs::create_dir_all(&data).unwrap();
    let copy = config_for(
        &dir.path().join("vault"),
        &dir.path().join("webapp").join("md"),
        &data,
    );
    open_reader(&config.index_db())
        .unwrap()
        .execute("VACUUM INTO ?1", [copy.index_db().to_str().unwrap()])
        .unwrap();
    let hold = hold::set(format!(
        "load:{}",
        testing::real(&copy.index_db()).display()
    ));
    let writer = Writer::spawn_with(
        &copy.index_db(),
        &copy.personal_db(),
        Some(Box::new(HashEmbedder::new("test-model", 16, Device::Cpu))),
        None,
        None,
    )
    .unwrap();
    hold.wait_reached();

    let found = search_with(&copy, &writer, "red kayak", &traced(), &Access::all()).unwrap();
    assert_eq!(paths(&found.hits), ["vault/kayak.md"]);
    let record = found.trace.expect("the caller asked for the trace");
    assert!(!record.vectors_ran());
    assert_eq!(record.vectors, vector::STORE_LOADING);
    assert_eq!(writer.jobs().searches().keyword_only, 1);
    let vectors = record
        .lists
        .iter()
        .find(|list| list.name == "vector_notes")
        .expect("the list is named");
    assert_eq!(
        (vectors.rows, vectors.why.as_deref()),
        (0, Some(vector::STORE_LOADING))
    );

    // personal.db has no chunk, so its missing set is no reason once the index is loaded
    hold.release();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let found = search_with(&copy, &writer, "red kayak", &traced(), &Access::all()).unwrap();
        let record = found.trace.expect("the caller asked for the trace");
        if record.vectors_ran() {
            break;
        }
        assert!(Instant::now() < deadline, "vectors: {}", record.vectors);
        thread::sleep(Duration::from_millis(10));
    }
}

/// A file that has chunks and no complete set gives the search nothing to scan
#[test]
fn a_search_of_a_file_with_no_complete_vector_set_says_so_in_its_trace() {
    let release = Arc::new(AtomicBool::new(false));
    let dir = tempfile::tempdir().unwrap();
    let (vault, notes, data) = (
        dir.path().join("vault"),
        dir.path().join("webapp").join("md"),
        dir.path().join("data"),
    );
    for path in [&data, &vault, &notes] {
        fs::create_dir_all(path).unwrap();
    }
    let config = config_for(&vault, &notes, &data);
    // Query embeds answer at once and chunk embeds wait, so the first set never completes
    let writer = Writer::spawn_with(
        &config.index_db(),
        &config.personal_db(),
        Some(Box::new(StuckChunks {
            inner: HashEmbedder::new("test-model", 16, Device::Cpu),
            release: Arc::clone(&release),
            stop: Arc::new(AtomicBool::new(false)),
        })),
        None,
        None,
    )
    .unwrap();
    let _release = Release(Arc::clone(&release));
    // The stuck chunk group holds the embedder, so the search takes its query vector from the cache
    let primed = writer.embed_query_within("red kayak", NO_WAIT).unwrap();
    assert!(matches!(primed, db::QueryVector::Ready(_)));
    upsert_note(
        &writer,
        "vault/kayak.md",
        "The red kayak is stored in the shed",
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    let record = loop {
        let found = search_with(&config, &writer, "red kayak", &traced(), &Access::all()).unwrap();
        assert_eq!(paths(&found.hits), ["vault/kayak.md"]);
        let record = found.trace.expect("the caller asked for the trace");
        // The first load of the store may still run
        if record.vectors == vector::NO_VECTOR_SET {
            break record;
        }
        assert!(Instant::now() < deadline, "vectors: {}", record.vectors);
        thread::sleep(Duration::from_millis(10));
    };
    assert!(!record.vectors_ran());
}

#[test]
fn the_trace_names_the_hits_the_token_budget_served_short() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    fs::create_dir_all(&notes).unwrap();
    // Twelve sessions, each one turn of its own words that fills its clip and fits one chunk,
    // so ten best turns pass the budget
    for n in 0..12 {
        let words: Vec<String> = (0..70).map(|i| format!("alpha{n}x{i}")).collect();
        let filler = words.join(" ");
        write(
            &data.join(format!("raw/claude/2026-10/s{n}.md")),
            &format!(
                "---\nname: s{n}\ntitle: session {n}\ntype: session\nscope: project\nproject: shop\nstatus: active\nagent: claude\n---\n\n# session {n}\n\n## user\n\nzebrafinch {filler}\n"
            ),
        );
    }
    let config = config_for(&vault, &notes, &data);
    ingest::run(&config).unwrap();
    let found = search(&config, "zebrafinch", &traced()).unwrap();
    assert_eq!(found.hits.len(), 10);
    let record = found.trace.expect("the caller asked for the trace");
    let sizes: Vec<usize> = found
        .hits
        .iter()
        .map(|hit| chunk::count_tokens(&hit.snippet))
        .collect();
    // A cut snippet can count a token or two over when its last word is cut
    let short: Vec<i64> = found
        .hits
        .iter()
        .zip(&sizes)
        .filter(|(_, size)| **size < TURN_TOKENS / 2)
        .map(|(hit, _)| hit.chunk_id)
        .collect();
    assert!(!short.is_empty(), "no hit was past the budget: {sizes:?}");
    let named: Vec<i64> = record.shortened.iter().map(|row| row.chunk).collect();
    assert_eq!(named, short);
    assert!(
        record.dropped.iter().all(|row| row.why != "token budget"),
        "{:?}",
        record.dropped
    );
    assert_eq!(record.hits.len(), 10);
}

#[test]
fn a_search_held_past_the_slow_bound_warns_once_and_names_the_stage() {
    let release = Arc::new(AtomicBool::new(false));
    let (dir, mut config, writer) = stuck_writer(&release);
    let _release = Release(Arc::clone(&release));
    let log = dir.path().join("search.log");
    writer
        .jobs()
        .set_search_log(SearchLog::open(log.clone(), u64::MAX).unwrap());
    // The stuck embed holds the query vector stage for its whole wait, which is past this bound
    config.search.slow_ms = u64::try_from(QUERY_VECTOR_WAIT.as_millis()).unwrap() - 20;
    let started = Instant::now();
    search_with(
        &config,
        &writer,
        "backlogprobe",
        &Filters::default(),
        &Access::all(),
    )
    .unwrap();
    assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
    assert_eq!(writer.jobs().searches().slow, 1);
    let deadline = Instant::now() + NO_WAIT;
    while log_lines(&log).is_empty() {
        assert!(
            Instant::now() < deadline,
            "the slow line never reached the log"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let line = &log_lines(&log)[0];
    assert_eq!(line["kind"], "slow", "{line}");
    assert!(
        line["ms"]["query_vector"].as_u64() >= Some(config.search.slow_ms),
        "the line does not show the stage that was held: {line}"
    );
    assert_eq!(line["vectors"], "query vector late", "{line}");
    assert_eq!(line["query"], "backlogprobe", "{line}");
    assert_eq!(line["caller"], "cli", "{line}");
    assert_eq!(line["rows"]["notes"], 1, "{line}");
    assert_eq!(line["plain"], true, "{line}");

    // Nothing holds this search, and its bound is far above any load on the machine
    release.store(true, Ordering::SeqCst);
    config.search.slow_ms = u64::try_from(BLOCKED.as_millis()).unwrap();
    search_with(
        &config,
        &writer,
        "backlogprobe",
        &Filters::default(),
        &Access::all(),
    )
    .unwrap();
    assert_eq!(writer.jobs().searches().slow, 1, "a fast search warned");
    assert_eq!(log_lines(&log).len(), 1, "a fast search wrote a line");
    let health = writer.jobs().searches();
    assert!(health.slowest.contains_key("query_vector"), "{health:?}");
}
