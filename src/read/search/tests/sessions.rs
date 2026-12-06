use std::cell::Cell;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::time::{Duration, Instant, SystemTime};
use std::{fs, thread};

use anyhow::Result;
use rusqlite::Connection;
use rusqlite::types::Value;

use super::{
    Fifos, RankedChunkOnly, WindowEmbedder, budget_hit, config_for, far_hit, far_turn_session,
    full_detail, kayak_hits, kayak_hits_with, paths, pooled, served, session_and_note,
    session_chunk, session_chunks_reading_every_text, session_row, ten_sessions, traced,
    two_turn_sessions, wait_for_vectors, write,
};
use crate::ml::device::Device;
use crate::ml::embed::HashEmbedder;
use crate::read::search::SPENT;
use crate::read::search::evidence::{
    ANSWER_TOKENS, BRIEF_TOKENS, SESSION_READ_CHUNKS, TOOL_LINE_TOKENS, also_tokens, answer_only,
    best_turns, distilled_sql, hit_tokens, mix_scores, neighbor_turns, place_further, prose,
    serving, session_chunks, session_chunks_sql, trim_budget,
};
use crate::read::search::evidence::{SESSION_READS, STARTS, STARTS_CUT};
use crate::read::search::lanes::DETAILED_TURNS;
use crate::read::search::rank::boosted_score;
use crate::read::search::served_json;
use crate::read::search::trace::{self, Trace, TurnScores};
use crate::read::search::{
    EVIDENCE_ENDS, Evidence, Hit, MAX_TURNS, Part, Picked, PlacedTurn, Pooled, Ref,
    SECOND_TURN_HITS, SessionChunk, SessionTurn, TOKEN_BUDGET, TURN_TOKENS, detailed, get_local,
    meaning_words, search, search_with,
};
use crate::store::acl::{Access, Acl};
use crate::store::db::Writer;
use crate::store::filters::{Ask, DEFAULT_LIMIT, DETAILED_HITS, Filters, filter_sql};
use crate::store::sqlite::{Db, open_reader};
use crate::testing::NO_WAIT;
use crate::{ml::embed, store::sqlite, text::chunk, upkeep::ingest};

#[test]
fn a_session_that_holds_the_named_path_ranks_first() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    fs::create_dir_all(&notes).unwrap();
    // Every session talks about the retry and the client, one names the file
    for n in 0..6 {
        let detail = if n == 3 {
            "The fix went into src/github/http.rs.".to_string()
        } else {
            format!(
                "The retry in the github http client was discussed again, round {n}, retry retry client client."
            )
        };
        write(
            &data.join(format!("raw/claude/2026-10/s{n}.md")),
            &format!(
                "---\nname: s{n}\ntitle: session {n}\ntype: session\nscope: project\nproject: shop\nstatus: active\nagent: claude\n---\n\n# session {n}\n\n## user\n\nwhere does the retry of the client live\n\n## assistant\n\n{detail}\n"
            ),
        );
    }
    let config = config_for(&vault, &notes, &data);
    ingest::run(&config).unwrap();
    let hits = search(
        &config,
        "where is the retry of the client in src/github/http.rs",
        &Filters::default(),
    )
    .unwrap()
    .hits;
    assert_eq!(
        paths(&hits).first().map(String::as_str),
        Some("sessions/claude/2026-10/s3.md"),
        "{:?}",
        paths(&hits)
    );
}

#[test]
fn full_detail_shows_the_turns_around_every_hit() {
    assert_eq!(detailed(None, 10).unwrap(), DETAILED_HITS);
    assert_eq!(detailed(Some("brief"), 10).unwrap(), DETAILED_HITS);
    assert_eq!(detailed(Some("full"), 10).unwrap(), 10);
    assert!(detailed(Some("more"), 10).is_err());

    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    fs::create_dir_all(&notes).unwrap();
    for n in 0..5 {
        let mut body = format!(
            "---\nname: s{n}\ntitle: session {n}\ntype: session\nscope: project\nproject: shop\nstatus: active\nagent: claude\n---\n\n# session {n}\n"
        );
        let topic = ["garden", "piano", "taxes", "football", "bakery"][n];
        for i in 0..9 {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            let text = if i == 4 {
                format!("kayak number {n} was red")
            } else {
                format!("{topic}{i}a {topic}{i}b {topic}{i}c {topic}{i}d")
            };
            let _ = write!(body, "\n## {role}\n\n{text}\n");
        }
        write(&data.join(format!("raw/claude/2026-10/s{n}.md")), &body);
    }
    let config = config_for(&vault, &notes, &data);
    ingest::run(&config).unwrap();
    let filters = Filters {
        detailed: detailed(Some("full"), 10).unwrap(),
        ..Filters::default()
    };
    let hits = search(&config, "kayak red", &filters).unwrap().hits;
    assert_eq!(hits.len(), 5, "{:?}", paths(&hits));
    for hit in &hits {
        let evidence = hit.evidence.as_ref().unwrap();
        let shown = evidence.earlier.len()
            + usize::from(evidence.before.is_some())
            + usize::from(evidence.after.is_some())
            + evidence.later.len();
        assert_eq!(shown, 2 * DETAILED_TURNS, "{evidence:?}");
    }
}

#[test]
fn a_raw_session_is_found_with_source_sessions_and_is_not_demoted() {
    let tree = session_and_note();
    let hits = search(
        &tree.config,
        "session-archive-target-term",
        &Filters {
            source: Some("sessions".into()),
            ..Filters::default()
        },
    )
    .unwrap()
    .hits;
    assert_eq!(paths(&hits), ["sessions/claude/2026-10/sess.md"]);
    assert!(
        hits[0].snippet.contains("Alpha padding"),
        "{:?}",
        hits[0].snippet
    );

    let ranked = paths(&tree.search("session-archive-target-term"));
    assert!(
        ranked
            .iter()
            .any(|p| p == "sessions/claude/2026-10/sess.md")
            && ranked.iter().any(|p| p == "vault/global/live.md"),
        "{ranked:?}"
    );
    let now = SystemTime::now();
    let score = |path: &str| boosted_score(1.0, None, "active", path, None, None, now);
    assert_eq!(
        score("sessions/claude/2026-10/sess.md"),
        score("vault/global/live.md")
    );
}

#[test]
fn a_raw_session_hit_carries_its_neighboring_turns_and_distilled_notes() {
    let tree = session_and_note();
    let hits = full_detail(&tree, "session-archive-target-term");
    let session = hits
        .iter()
        .find(|hit| hit.path == "sessions/claude/2026-10/sess.md")
        .unwrap();
    let evidence = session
        .evidence
        .as_ref()
        .expect("a session hit has evidence");
    let before = evidence.before.as_ref().expect("a turn before the hit");
    let after = evidence.after.as_ref().expect("a turn after the hit");
    assert!(before.text.starts_with("turn"), "{before:?}");
    assert!(after.text.starts_with("turn"), "{after:?}");
    let n = |text: &str| -> usize { text[4..].split(' ').next().unwrap().parse().unwrap() };
    assert!(n(&before.text) < 8 && n(&after.text) > 8, "{evidence:?}");
    assert_eq!(
        evidence
            .distilled
            .iter()
            .map(|r| r.path.as_str())
            .collect::<Vec<_>>(),
        ["vault/projects/shop/port.md"]
    );
    let note = hits
        .iter()
        .find(|hit| hit.path == "vault/global/live.md")
        .unwrap();
    assert!(note.evidence.is_none());
}

#[test]
fn a_session_hit_serves_its_best_turn_with_the_turns_around_it() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    fs::create_dir_all(&notes).unwrap();
    // Every turn says trip, only the middle one names the kayak
    write(
        &data.join("raw/claude/2026-10/sess.md"),
        "---\nname: sess\ntitle: raw session\ntype: session\nscope: project\nproject: shop\nstatus: active\nagent: claude\n---\n\n# raw session\n\n## user\n\nthe trip planning started\n\n## assistant\n\nthe kayak trip was in May\n\n## user\n\nthe trip photos came later\n",
    );
    let config = config_for(&vault, &notes, &data);
    ingest::run(&config).unwrap();

    let filters = Filters {
        detailed: detailed(Some("full"), DEFAULT_LIMIT).unwrap(),
        ..Filters::default()
    };
    let hits = search(&config, "when was the kayak trip", &filters)
        .unwrap()
        .hits;
    let hit = hits
        .iter()
        .find(|hit| hit.path == "sessions/claude/2026-10/sess.md")
        .expect("the session is found");
    assert_eq!(hit.snippet, "the kayak trip was in May");
    let evidence = hit.evidence.as_ref().expect("a session hit has evidence");
    let text = |turn: &Option<SessionTurn>| turn.as_ref().map(|turn| turn.text.clone());
    assert_eq!(
        text(&evidence.before).as_deref(),
        Some("the trip planning started")
    );
    assert_eq!(
        text(&evidence.after).as_deref(),
        Some("the trip photos came later")
    );
}

#[test]
fn a_brief_search_serves_no_turns_around_its_hits_and_full_detail_serves_them_on_every_hit() {
    let shown = |evidence: &Evidence| {
        evidence.earlier.len()
            + usize::from(evidence.before.is_some())
            + usize::from(evidence.after.is_some())
            + evidence.later.len()
    };
    let hits = kayak_hits(4);
    assert_eq!(hits.len(), 5, "{:?}", paths(&hits));
    for hit in &hits {
        assert!(hit.snippet.starts_with("kayak number"), "{:?}", hit.snippet);
        let evidence = hit.evidence.as_ref().unwrap();
        assert_eq!(shown(evidence), 0, "{evidence:?}");
    }
    let full = Filters {
        detailed: detailed(Some("full"), DEFAULT_LIMIT).unwrap(),
        ..Filters::default()
    };
    for hit in kayak_hits_with(4, &full) {
        let evidence = hit.evidence.as_ref().unwrap();
        assert_eq!(shown(evidence), 2 * DETAILED_TURNS, "{evidence:?}");
        let after = evidence.after.as_ref().unwrap();
        assert_eq!(after.role, "assistant", "{evidence:?}");
        assert!(after.text.contains("5a"), "{evidence:?}");
    }
}

#[test]
fn a_later_hit_whose_best_turn_is_the_assistants_shows_no_turn_after_it() {
    let hits = kayak_hits(5);
    assert_eq!(hits.len(), 5, "{:?}", paths(&hits));
    for hit in &hits[DETAILED_HITS..] {
        assert!(hit.snippet.starts_with("kayak number"), "{:?}", hit.snippet);
        let evidence = hit.evidence.as_ref().unwrap();
        assert!(
            evidence.before.is_none() && evidence.after.is_none(),
            "{evidence:?}"
        );
    }
}

#[test]
fn the_answer_after_a_later_hit_is_clipped_counted_and_given_up_before_the_hit_is_cut() {
    let turn = |role: &str, text: &str| SessionTurn {
        role: role.into(),
        text: text.into(),
    };
    let long = "word ".repeat(300);
    let mut evidence = Evidence {
        before: Some(turn("assistant", "earlier")),
        after: Some(turn("assistant", &long)),
        ..Evidence::default()
    };
    answer_only(&mut evidence);
    assert!(evidence.before.is_none());
    let answer = evidence.after.clone().unwrap();
    assert_eq!(chunk::count_tokens(&answer.text), ANSWER_TOKENS);
    let mut asked = Evidence {
        after: Some(turn("user", "and another thing")),
        ..Evidence::default()
    };
    answer_only(&mut asked);
    assert!(asked.after.is_none());

    // 22 tokens a hit, and 100 for the answer: the second hit fits only without it
    let snippet = "word ".repeat(20);
    let hit = |n: usize| {
        let mut hit = budget_hit(n, "title", &snippet);
        hit.evidence = Some(evidence.clone());
        hit
    };
    assert_eq!(hit_tokens(&hit(1)), 22);
    let out = trim_budget(
        vec![hit(1), hit(2)],
        100,
        &HashSet::new(),
        1,
        &mut Trace::start(Ask::default()),
    );
    assert_eq!(out[1].snippet, snippet);
    assert!(out[1].evidence.as_ref().unwrap().after.is_none());
    // With room for it the answer stays and uses the budget, so the third hit loses its turns
    let out = trim_budget(
        vec![hit(1), hit(2), hit(3)],
        150,
        &HashSet::new(),
        1,
        &mut Trace::start(Ask::default()),
    );
    assert!(out[1].evidence.as_ref().unwrap().after.is_some());
    assert_eq!(out[2].snippet, snippet);
    assert!(out[2].evidence.as_ref().unwrap().after.is_none());
    let out = trim_budget(
        vec![hit(1), hit(2), hit(3)],
        150,
        &HashSet::new(),
        3,
        &mut Trace::start(Ask::default()),
    );
    assert!(out[2].evidence.as_ref().unwrap().after.is_some());
}

#[test]
fn a_session_hit_serves_the_best_turn_of_its_session_when_another_chunk_holds_it() {
    let tree = far_turn_session(12);
    let before = {
        let _only = RankedChunkOnly::new();
        far_hit(&tree)
    };
    assert_eq!(before.snippet, "where did the kayak go");
    SESSION_READS.with(|reads| reads.set(0));
    let hit = far_hit(&tree);
    assert_eq!(SESSION_READS.with(Cell::get), 1);
    assert_eq!(
        hit.snippet,
        "the zanzibar paddle for the kayak is in the shed"
    );
    assert_eq!(hit.role.as_deref(), Some("user"));
    // The turns around it come from the chunk that holds it
    let evidence = hit.evidence.as_ref().unwrap();
    let before_it = evidence.before.as_ref().expect("the turn before");
    assert!(before_it.text.starts_with("far11 "), "{before_it:?}");
    assert_eq!(
        evidence.after.as_ref().map(|turn| turn.text.as_str()),
        Some("noted at the far end")
    );
    assert!(evidence.also.is_none() && evidence.turn.is_none());
    // The hit is the same doc and the same chunk at the same score: only what it shows moved
    assert_eq!(
        (&hit.id, hit.chunk_id, hit.score),
        (&before.id, before.chunk_id, before.score)
    );
}

#[test]
fn a_session_read_past_the_evidence_deadline_serves_the_chunk_that_ranked() {
    let tree = far_turn_session(12);
    SESSION_READS.with(|reads| reads.set(0));
    SPENT.with(|spent| spent.set(EVIDENCE_ENDS));
    let hits = tree.search("zanzibar paddle kayak");
    SPENT.with(|spent| spent.set(Duration::ZERO));
    let hit = hits
        .iter()
        .find(|hit| hit.path == "sessions/claude/2026-10/far.md")
        .expect("the session is found");
    assert_eq!(SESSION_READS.with(Cell::get), 0);
    assert_eq!(hit.snippet, "where did the kayak go");
    assert!(hit.evidence.as_ref().unwrap().skipped);
}

#[test]
fn a_hit_whose_chunk_holds_the_best_turn_serves_what_it_served_before_the_session_was_read() {
    let tree = session_and_note();
    let query = "session-archive-target-term";
    let before = {
        let _only = RankedChunkOnly::new();
        tree.search(query)
    };
    SESSION_READS.with(|reads| reads.set(0));
    let after = tree.search(query);
    assert_eq!(SESSION_READS.with(Cell::get), 1, "the session was not read");
    assert_eq!(before.len(), after.len());
    for (before, after) in before.into_iter().zip(after) {
        assert_eq!(
            (before.chunk_id, &before.role),
            (after.chunk_id, &after.role)
        );
        assert_eq!(
            serde_json::to_value(&before).unwrap(),
            serde_json::to_value(&after).unwrap()
        );
    }
}

#[test]
fn a_session_is_read_through_the_callers_grants_and_at_most_16_chunks_of_it() {
    let tree = far_turn_session(200);
    let conn = sqlite::reader(&tree.config.index_db()).unwrap();
    let chunks: Vec<(i64, i64)> = conn
        .prepare(
            "SELECT c.id, c.doc_id FROM chunks c JOIN docs d ON d.id = c.doc_id
             WHERE d.path = 'sessions/claude/2026-10/far.md' ORDER BY c.ordinal",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(chunks.len() > 2 * SESSION_READ_CHUNKS, "{}", chunks.len());
    let row_at = |at: usize| {
        let mut row = pooled("sessions/claude/2026-10/far.md", chunks[at].0, "");
        row.doc_id = chunks[at].1;
        row
    };
    let ids = |row: &Pooled, access: &Access| -> Vec<i64> {
        session_chunks(&conn, row, access)
            .unwrap()
            .iter()
            .map(|chunk| chunk.id)
            .collect()
    };
    let all: Vec<i64> = chunks.iter().map(|(id, _)| *id).collect();
    // The nearest 16 in session order: from the head of the session, and around a middle chunk
    assert_eq!(ids(&row_at(0), &Access::all()), all[..SESSION_READ_CHUNKS]);
    assert_eq!(ids(&row_at(20), &Access::all()), all[12..28]);

    let access = |grant: &str| {
        Acl::parse(&format!("[client.agent]\ngrants = [{grant}]\n"))
            .unwrap()
            .access_for("agent")
    };
    let other = access(r#"{ scope = "global", perm = "read" }"#);
    assert_eq!(ids(&row_at(0), &other), Vec::<i64>::new());
    let tenor = access(r#"{ scope = "project", project = "tenor", perm = "read" }"#);
    assert_eq!(ids(&row_at(0), &tenor), Vec::<i64>::new());
    let shop = access(r#"{ scope = "project", project = "shop", perm = "read" }"#);
    assert_eq!(ids(&row_at(0), &shop), all[..SESSION_READ_CHUNKS]);
}

#[test]
fn a_session_read_from_the_index_first_returns_what_reading_every_text_returned() {
    let tree = far_turn_session(400);
    let path = tree.config.index_db();
    let doc: i64 = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT id FROM docs WHERE path = 'sessions/claude/2026-10/far.md'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    // Gaps in the ordinals, near the head, in the middle and near the end
    let write = Connection::open(&path).unwrap();
    let last: i64 = write
        .query_row(
            "SELECT max(ordinal) FROM chunks WHERE doc_id = ?1",
            [doc],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        last > i64::try_from(3 * SESSION_READ_CHUNKS).unwrap(),
        "{last}"
    );
    for ordinal in [2, 3, last / 2 - 1, last / 2 + 4, last / 2 + 5, last - 7] {
        write
            .execute(
                "DELETE FROM chunks WHERE doc_id = ?1 AND ordinal = ?2",
                [doc, ordinal],
            )
            .unwrap();
    }
    drop(write);
    let conn = sqlite::reader(&path).unwrap();
    let chunks: Vec<i64> = conn
        .prepare("SELECT id FROM chunks WHERE doc_id = ?1 ORDER BY ordinal")
        .unwrap()
        .query_map([doc], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let access = |grant: &str| {
        Acl::parse(&format!("[client.agent]\ngrants = [{grant}]\n"))
            .unwrap()
            .access_for("agent")
    };
    let grants = [
        Access::all(),
        access(r#"{ scope = "project", project = "shop", perm = "read" }"#),
        access(r#"{ scope = "project", project = "tenor", perm = "read" }"#),
    ];
    let compare = |conn: &Connection| {
        for (at, id) in chunks.iter().enumerate() {
            let mut row = pooled("sessions/claude/2026-10/far.md", *id, "");
            row.doc_id = doc;
            for grant in &grants {
                let now: Vec<(i64, Option<String>, String, i64)> =
                    session_chunks(conn, &row, grant)
                        .unwrap()
                        .into_iter()
                        .map(|chunk| (chunk.id, chunk.heading, chunk.text, chunk.start))
                        .collect();
                assert_eq!(
                    now,
                    session_chunks_reading_every_text(conn, &row, grant),
                    "{at}"
                );
            }
        }
    };
    compare(&conn);

    // A chunk with no offset yet empties the reads that reach it, and only those
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE chunks SET byte_start = NULL WHERE id = ?1",
            [chunks[chunks.len() / 3]],
        )
        .unwrap();
    let conn = sqlite::reader(&path).unwrap();
    compare(&conn);
}

#[test]
fn a_session_read_chooses_its_chunks_from_the_index_without_their_text() {
    let tree = far_turn_session(2);
    let conn = sqlite::reader(&tree.config.index_db()).unwrap();
    let shop = Acl::parse(
        "[client.agent]\ngrants = [{ scope = \"project\", project = \"shop\", perm = \"read\" }]\n",
    )
    .unwrap()
    .access_for("agent");
    for access in [Access::all(), shop] {
        let (grant, grant_args) = access.sql();
        let mut args = vec![Value::Integer(1), Value::Integer(1)];
        args.extend(grant_args.into_iter().map(Value::Text));
        let plan: Vec<String> = conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {}",
                session_chunks_sql(&grant)
            ))
            .unwrap()
            .query_map(rusqlite::params_from_iter(args), |row| row.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let has = |words: &str| plan.iter().any(|step| step.starts_with(words));
        assert!(has("SEARCH n USING COVERING INDEX"), "{plan:#?}");
        assert!(has("SEARCH c USING INTEGER PRIMARY KEY"), "{plan:#?}");
        // The only scan is of the 16 ids the inner select chose
        let scans: Vec<&String> = plan
            .iter()
            .filter(|step| step.starts_with("SCAN "))
            .collect();
        assert_eq!(scans, ["SCAN near"], "{plan:#?}");
        assert!(!has("SEARCH n USING INDEX"), "{plan:#?}");
    }
}

#[test]
fn the_chunk_that_ranked_keeps_a_tie_and_a_second_turn_stays_clear_of_the_turns_shown() {
    let first = "## user\n\nthe kayak trip\n\n## assistant\n\nfine\n";
    let second = "## user\n\nthe kayak trip again\n\n## assistant\n\nok\n\n## user\n\nnothing\n\n## assistant\n\nplain\n\n## user\n\nkayak trip photos\n";
    let rows = [session_row(None, first)];
    let chunks = [session_chunk(1, 0, first), session_chunk(2, 1000, second)];
    let pick = |query: &str, chunks: &[SessionChunk], gap: Option<usize>| {
        let (weights, mut ranked) = best_turns(query, &rows);
        let served = serving(&rows[0], ranked.remove(0), chunks, &weights, gap);
        let place = |turn: Option<Picked>| turn.map(|turn| (turn.chunk_id, turn.at));
        (place(served.best), place(served.also))
    };
    // Three turns score the same, and the one in the chunk that ranked stays
    assert_eq!(pick("kayak trip", &chunks, None), (Some((1, 1)), None));
    // One turn between is enough for a hit that shows no turns around its best turn
    assert_eq!(
        pick("kayak trip", &chunks, Some(1)),
        (Some((1, 1)), Some((2, 3)))
    );
    // A hit that shows 3 turns on each side takes the turn past them
    assert_eq!(
        pick("kayak trip", &chunks, Some(3)),
        (Some((1, 1)), Some((2, 7)))
    );
    // With no chunks read, the turn that ranked is served alone
    assert_eq!(pick("kayak trip", &[], Some(1)), (Some((1, 1)), None));

    // A turn of another chunk that holds more of the query's words wins
    let third = "## assistant\n\nthe kayak trip to zanzibar by ferry\n";
    let chunks = [
        session_chunk(1, 0, first),
        session_chunk(2, 1000, second),
        session_chunk(3, 2000, third),
    ];
    let (best, also) = pick("kayak trip zanzibar ferry", &chunks, Some(3));
    assert_eq!(best, Some((3, 8)));
    // The turns with two of the four words hold under half of the best turn's weight
    assert_eq!(also, None);

    // Two chunks that overlap hold one turn twice, and it is one turn
    let overlap = "## assistant\n\nfine\n\n## user\n\nkayak trip photos\n";
    let start = i64::try_from(first.find("## assistant").unwrap()).unwrap();
    let chunks = [session_chunk(1, 0, first), session_chunk(2, start, overlap)];
    assert_eq!(
        pick("kayak trip", &chunks, Some(1)),
        (Some((1, 1)), Some((2, 3)))
    );
}

#[test]
fn the_pick_serves_each_first_hit_its_best_turn_and_the_best_turns_of_every_session() {
    let tree = two_turn_sessions(5);
    let hits = tree.search("kayak red");
    assert_eq!(hits.len(), 5, "{:?}", paths(&hits));
    for hit in &hits {
        assert!(hit.snippet.starts_with("kayak number"), "{:?}", hit.snippet);
        let evidence = hit.evidence.as_ref().unwrap();
        assert_eq!(evidence.turn, Some(2), "{evidence:?}");
        let also = evidence
            .also
            .as_ref()
            .expect("the second turn fits the budget");
        assert_eq!((also.turn, also.role.as_deref()), (8, Some("assistant")));
        assert!(also.text.starts_with("the red kayak"), "{also:?}");
        // The pick serves the turns that match and none beside them
        assert!(
            evidence.before.is_none()
                && evidence.after.is_none()
                && evidence.earlier.is_empty()
                && evidence.later.is_empty(),
            "{evidence:?}"
        );
    }
}

#[test]
fn get_with_turns_returns_the_turns_a_search_hit_numbers() {
    let tree = two_turn_sessions(1);
    let hit = tree.search("kayak red").remove(0);
    let evidence = hit.evidence.as_ref().unwrap();
    assert_eq!(evidence.turn, Some(2), "{evidence:?}");
    let note = get_local(&tree.config, &hit.id, Part::turns("2-3")).unwrap();
    assert_eq!(
        note.body,
        "## assistant\n\nkayak number 0 was red and it was bought for trip0\n\n## user\n\ntopic0x2a topic0x2b topic0x2c topic0x2d\n\n"
    );
    assert_eq!((note.turns.as_deref(), note.total), (Some("2-3"), Some(9)));
    let also = evidence.also.as_ref().expect("a second turn");
    let at = also.turn.to_string();
    let note = get_local(&tree.config, &hit.id, Part::turns(&at)).unwrap();
    assert!(note.body.contains(&also.text), "{}", note.body);

    let past = get_local(&tree.config, &hit.id, Part::turns("10-12"))
        .unwrap_err()
        .to_string();
    assert!(past.contains("turns 1-9 are valid"), "{past}");
    let lines = Part::lines("1-3");
    let err = get_local(&tree.config, &hit.id, lines)
        .unwrap_err()
        .to_string();
    assert!(err.contains("is a session"), "{err}");
}

#[test]
fn a_turn_range_serves_at_most_max_turns() {
    let tree = far_turn_session(MAX_TURNS + 10);
    let hit = far_hit(&tree);
    let note = get_local(&tree.config, &hit.id, Part::turns("1-1000")).unwrap();
    assert_eq!(note.turns, Some(format!("1-{MAX_TURNS}")));
    assert_eq!(note.total, Some(MAX_TURNS + 14));
    let headings = note
        .body
        .lines()
        .filter(|line| *line == "## user" || *line == "## assistant")
        .count();
    assert_eq!(headings, MAX_TURNS);
}

#[test]
fn a_hit_that_serves_several_further_turns_lists_them_in_also_in_session_order() {
    let mut evidence = Evidence::default();
    let turn = |at: usize| PlacedTurn {
        turn: at,
        role: Some("user".into()),
        text: format!("turn {at}"),
    };
    place_further(&mut evidence, Some(2), vec![turn(9), turn(5)]);
    assert_eq!(evidence.turn, Some(2));
    assert!(evidence.also.is_none());
    assert_eq!(evidence.also_list, [turn(5), turn(9)]);
    let mut hit = budget_hit(1, "title", "turn 2");
    hit.evidence = Some(evidence.clone());
    assert_eq!(also_tokens(&hit), 6);
    let served = served_json(hit).unwrap();
    assert!(
        served.contains(r#""evidence":{"turn":2,"also":[{"turn":5,"#),
        "{served}"
    );
    // One further turn is `also` alone, and none leaves the snippet's turn unset
    place_further(&mut evidence, Some(2), vec![turn(7)]);
    assert_eq!(
        (evidence.also.clone(), evidence.also_list.len()),
        (Some(turn(7)), 0)
    );
    place_further(&mut evidence, Some(2), Vec::new());
    assert!(evidence.turn.is_none() && evidence.also.is_none());
}

#[test]
fn with_no_query_vector_the_pick_scores_its_turns_by_words_alone() {
    let tree = two_turn_sessions(5);
    let found = search(&tree.config, "kayak red", &traced()).unwrap();
    let record = found.trace.as_ref().unwrap();
    // Five sessions with two matching turns each, and no vector for any
    assert_eq!(
        record.turn_scores,
        Some(TurnScores {
            vector: 0,
            words: 10
        })
    );
    assert_eq!(found.hits.len(), 5);
    // With no vector score a turn keeps its word score, scaled, so the word order stays
    assert_eq!(mix_scores(&[4.0, 2.0, 1.0], &[None; 3]), [1.0, 0.5, 0.25]);
    // Full detail serves no pick
    let full = Filters {
        detailed: detailed(Some("full"), DEFAULT_LIMIT).unwrap(),
        ..traced()
    };
    let found = search(&tree.config, "kayak red", &full).unwrap();
    assert_eq!(found.trace.as_ref().unwrap().turn_scores, None);
}

#[test]
fn with_vectors_the_pick_scores_each_turn_by_its_words_and_its_vector() {
    let tree = two_turn_sessions(5);
    let writer = Writer::spawn_with(
        &tree.config.index_db(),
        &tree.config.personal_db(),
        Some(Box::new(HashEmbedder::new("test-model", 16, Device::Cpu))),
        None,
        None,
    )
    .unwrap();
    // The writer embeds the five session chunks the keyword ingest left without vectors
    wait_for_vectors(&tree.config.index_db(), 5);
    let found = search_with(
        &tree.config,
        &writer,
        "kayak red",
        &traced(),
        &Access::all(),
    )
    .unwrap();
    assert_eq!(found.trace.as_ref().unwrap().vectors, trace::RAN);
    assert_eq!(
        found.trace.as_ref().unwrap().turn_scores,
        Some(TurnScores {
            vector: 10,
            words: 0
        })
    );
    assert_eq!(found.hits.len(), 5);
}

#[test]
fn a_chunk_edited_through_the_writer_scores_its_turns_by_its_new_windows() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    fs::create_dir_all(&notes).unwrap();
    let path = data.join("raw/claude/2026-10/windows.md");
    let session = |tag: &str| {
        let mut body = "---\nname: windows\ntitle: windows\ntype: session\nscope: project\nproject: shop\nstatus: active\nagent: claude\n---\n\n# windows\n".to_string();
        for i in 0..8 {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            let filler: Vec<String> = (0..120).map(|w| format!("w{i}x{w}{tag}")).collect();
            let _ = write!(body, "\n## {role}\n\nkayak paddle {}\n", filler.join(" "));
        }
        body
    };
    write(&path, &session(""));
    let config = config_for(&vault, &notes, &data);
    ingest::run(&config).unwrap();
    let embedder = WindowEmbedder(HashEmbedder::new("test-model", 16, Device::Cpu));
    let writer = Writer::spawn_with(
        &config.index_db(),
        &config.personal_db(),
        Some(Box::new(embedder)),
        None,
        None,
    )
    .unwrap();
    let chunks = || -> Vec<(i64, String)> {
        let conn = open_reader(&config.index_db()).unwrap();
        let mut stmt = conn
            .prepare("SELECT id, text FROM chunks ORDER BY id")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let count = |chunks: &[(i64, String)]| i64::try_from(chunks.len()).unwrap();
    let before = chunks();
    wait_for_vectors(&config.index_db(), count(&before));
    let search = || {
        let found =
            search_with(&config, &writer, "kayak paddle", &traced(), &Access::all()).unwrap();
        let scores = found.trace.as_ref().unwrap().turn_scores.unwrap();
        assert!(scores.vector > 0, "{scores:?}");
        let served: Vec<String> = found
            .hits
            .into_iter()
            .map(|hit| served_json(hit).unwrap())
            .collect();
        served
    };
    search();

    // Every turn gets longer words, so the chunks take their ids again and their windows move
    write(&path, &session("wheelbarrow"));
    ingest::ingest_paths(&config, &writer, &[path]).unwrap();
    let after = chunks();
    let moved = |id: &i64, text: &String| {
        before
            .iter()
            .any(|(old, was)| old == id && embed::window_starts(was) != embed::window_starts(text))
    };
    let (id, text) = after
        .iter()
        .find(|(id, text)| moved(id, text))
        .expect("a chunk that kept its id and whose windows moved");
    wait_for_vectors(&config.index_db(), count(&after));
    let cut = STARTS_CUT.with(Cell::get);
    let warm = search();
    assert!(
        STARTS_CUT.with(Cell::get) > cut,
        "the edited chunk is cut again"
    );
    let kept = STARTS.with(|known| {
        known
            .borrow()
            .get(&(Db::Index, *id))
            .map(|(_, _, starts)| starts.clone())
    });
    assert_eq!(kept, Some(embed::window_starts(text)));
    // A thread that keeps no starts serves the same
    let cold = thread::scope(|scope| scope.spawn(search).join().unwrap());
    assert_eq!(warm, cold);
}

#[test]
fn with_full_detail_the_first_hits_serve_a_second_turn_of_their_session_and_the_later_hits_one() {
    let tree = two_turn_sessions(5);
    let hits = full_detail(&tree, "kayak red");
    assert_eq!(hits.len(), 5, "{:?}", paths(&hits));
    for (rank, hit) in hits.iter().enumerate() {
        assert!(hit.snippet.starts_with("kayak number"), "{:?}", hit.snippet);
        let evidence = hit.evidence.as_ref().unwrap();
        if rank >= SECOND_TURN_HITS {
            assert!(evidence.also.is_none() && evidence.turn.is_none());
            continue;
        }

        // In session order by their positions: the snippet is turn 2, the second turn is turn 8
        assert_eq!(evidence.turn, Some(2), "rank {rank}: {evidence:?}");
        let also = evidence.also.as_ref().expect("a second turn");
        assert_eq!((also.turn, also.role.as_deref()), (8, Some("assistant")));
        assert!(also.text.starts_with("the red kayak"), "{also:?}");
        // The turns around the snippet are the ones beside it, and none is the second turn
        assert_eq!((evidence.earlier.len(), evidence.later.len()), (0, 2));
        let served = served_json(hit.clone()).unwrap();
        assert!(
            served.contains(
                r#""evidence":{"turn":2,"also":{"turn":8,"role":"assistant","text":"the red kayak"#
            ),
            "{served}"
        );
    }
}

#[test]
fn ten_session_hits_with_the_pick_cost_their_tokens() {
    let tree = two_turn_sessions(10);
    let served = |hits: Vec<Hit>| -> Vec<String> {
        assert_eq!(hits.len(), 10);
        hits.into_iter()
            .map(|hit| served_json(hit).unwrap())
            .collect()
    };
    let tokens =
        |hits: &[String]| -> usize { hits.iter().map(|hit| chunk::count_tokens(hit)).sum() };
    let before = {
        let _only = RankedChunkOnly::new();
        served(tree.search("kayak red"))
    };
    SESSION_READS.with(|reads| reads.set(0));
    let hits = tree.search("kayak red");
    // One read for each session hit and no more
    assert_eq!(SESSION_READS.with(Cell::get), 10);
    let second: usize = hits.iter().map(also_tokens).sum();
    let after = served(hits);
    // The whole response and its first hit, before and after
    assert_eq!(
        (
            tokens(&before),
            tokens(&after),
            second,
            tokens(&before[..1]),
            tokens(&after[..1])
        ),
        (370, 700, 120, 37, 70),
        "{}
{}",
        before[0],
        after[0]
    );
}

#[test]
fn a_second_turn_counts_in_the_budget_and_the_third_hit_pays_for_it_with_its_far_turns() {
    let turn = |text: &str| SessionTurn {
        role: "user".into(),
        text: text.into(),
    };
    let snippet = "word ".repeat(20);
    let second = "also ".repeat(50);
    let far = "far ".repeat(40);
    let cost = chunk::count_tokens(&second);
    let hit = |n: usize| {
        let mut hit = budget_hit(n, "title", &snippet);
        hit.evidence = Some(Evidence {
            turn: Some(2),
            also: Some(PlacedTurn {
                turn: 9,
                role: Some("user".into()),
                text: second.clone(),
            }),
            earlier: vec![turn(&far)],
            later: vec![turn(&far)],
            ..Evidence::default()
        });
        hit
    };
    let hits = || vec![hit(1), hit(2), hit(3)];
    assert_eq!(hit_tokens(&hit(1)), 22);
    let has_second = |hit: &Hit| hit.evidence.as_ref().unwrap().also.is_some();
    let far_turns = |hit: &Hit| {
        let evidence = hit.evidence.as_ref().unwrap();
        evidence.earlier.len() + evidence.later.len()
    };

    // Room for three hits and two second turns: the third hit stays whole and gives its up
    let out = trim_budget(
        hits(),
        3 * 22 + 2 * cost,
        &HashSet::new(),
        0,
        &mut Trace::start(Ask::default()),
    );
    assert_eq!(
        out.iter().map(has_second).collect::<Vec<_>>(),
        [true, true, false]
    );
    assert_eq!(out[2].snippet, snippet);
    assert!(out[2].evidence.as_ref().unwrap().turn.is_none());
    // The second turns used the budget: a fourth hit that fits beside three bare hits is cut
    let mut four = hits();
    four.push(budget_hit(4, "title", &"word ".repeat(60)));
    let out = trim_budget(
        four,
        3 * 22 + 2 * cost + 30,
        &HashSet::new(),
        0,
        &mut Trace::start(Ask::default()),
    );
    assert_eq!(chunk::count_tokens(&out[3].snippet), BRIEF_TOKENS);

    // With everything in the budget nothing is given up
    let out = trim_budget(
        hits(),
        3 * (22 + cost),
        &HashSet::new(),
        DETAILED_HITS,
        &mut Trace::start(Ask::default()),
    );
    assert!(out.iter().all(has_second));
    assert_eq!(far_turns(&out[2]), 2);
    // One token short, the third hit gives up its far turns and every second turn stays
    let out = trim_budget(
        hits(),
        3 * (22 + cost) - 1,
        &HashSet::new(),
        DETAILED_HITS,
        &mut Trace::start(Ask::default()),
    );
    assert!(out.iter().all(has_second));
    assert_eq!(out.iter().map(far_turns).collect::<Vec<_>>(), [2, 2, 0]);
    // A hit served short shows no second turn
    let out = trim_budget(
        hits(),
        10,
        &HashSet::new(),
        DETAILED_HITS,
        &mut Trace::start(Ask::default()),
    );
    assert_eq!(
        out.iter().map(has_second).collect::<Vec<_>>(),
        [true, false, false]
    );
}

#[test]
fn a_turn_is_scored_and_served_by_its_prose_not_by_what_its_tools_printed() {
    // The question's turn holds a file its tool call read, the answer is the next turn
    let text = "## user\n\nwhere do we keep the boats\n\n### thinking\n\nkayak paddle river\n\n### tool: Read\n\n```\nkayak paddle river canoe\nkayak paddle river dock\n```\n\n## assistant\n\nThe kayak is in the shed.\n";
    let (role, snippet) = served("kayak paddle river", session_row(None, text)).unwrap();
    assert_eq!(role, Some("assistant"));
    assert_eq!(snippet, "The kayak is in the shed.");

    // Words that only a tool printed pick no turn, and a turn that wins shows only its prose
    assert!(served("canoe dock", session_row(None, text)).is_none());
    let (role, snippet) = served("where are the boats", session_row(None, text)).unwrap();
    assert_eq!(role, Some("user"));
    assert_eq!(snippet, "where do we keep the boats");
}

#[test]
fn an_identifier_only_a_tool_call_holds_wins_the_turn_and_shows_its_line() {
    let dump = "src/chunk.rs:12:const CHUNK: usize = 900;\n".repeat(30);
    let text = format!(
        "## user\n\nhow big is the budget\n\n## assistant\n\nI will look for it.\n\n### tool: Bash\n\n```\n{dump}src/search.rs:84:const TOKEN_BUDGET: usize = 2000;\n{dump}```\n\n## assistant\n\nIt is two thousand.\n"
    );
    let (role, snippet) = served("where is TOKEN_BUDGET set", session_row(None, &text)).unwrap();
    assert_eq!(role, Some("assistant"));
    assert_eq!(
        snippet,
        "I will look for it.\n…src/search.rs:84:const TOKEN_BUDGET: usize = 2000;"
    );
    // A long line is cut
    let wide = text.replace("usize = 2000;", &"usize ".repeat(200));
    let (_, snippet) = served("where is TOKEN_BUDGET set", session_row(None, &wide)).unwrap();
    let (_, line) = snippet.split_once("\n…").unwrap();
    assert_eq!(chunk::count_tokens(line), TOOL_LINE_TOKENS);
    // A plain word in the tool output wins nothing
    assert!(served("chunk", session_row(None, &text)).is_none());
}

#[test]
fn a_turn_with_no_prose_is_served_with_its_tool_calls() {
    let text =
        "## user\n\nlook it up\n\n## assistant\n\n### tool: Bash\n\n```\nthe kayak rack\n```\n";
    let (role, snippet) = served("kayak rack", session_row(None, text)).unwrap();
    assert_eq!(role, Some("assistant"));
    assert_eq!(snippet, "### tool: Bash\n\n```\nthe kayak rack\n```");
}

#[test]
fn a_heading_of_the_answer_does_not_end_its_prose() {
    let answer = "The plan.\n\n### Steps\n\nRun the kayak script.\n\n#### Notes\n\nNone.\n\n";
    for nested in [
        "### thinking\n\nhm\n",
        "### tool: Bash\n\nls\n",
        "### tool error: Bash\n\nno\n",
    ] {
        assert_eq!(prose(&format!("{answer}{nested}")), answer, "{nested}");
    }
    assert_eq!(prose(answer), answer);

    let text = format!("## user\n\nwhat now\n\n## assistant\n\n{answer}### tool: Bash\n\nls\n");
    let (_, snippet) = served("kayak script", session_row(None, &text)).unwrap();
    assert_eq!(snippet, answer.trim());
    let body =
        format!("# s\n\n## user\n\nthe match\n\n## assistant\n\n{answer}### tool: Bash\n\nls\n");
    let (_, after) = neighbor_turns(&body, "the match", 1);
    assert_eq!(after[0].text, answer.trim());
}

#[test]
fn the_text_before_the_first_turn_of_a_chunk_is_a_turn_of_no_named_speaker() {
    let text = "and so the kayak trip was in May.\n\n## user\n\nthanks for the trip dates\n";
    let (role, snippet) = served(
        "when was the kayak trip",
        session_row(Some("s / assistant"), text),
    )
    .unwrap();
    assert_eq!(role, None);
    assert_eq!(snippet, "and so the kayak trip was in May.");

    // The tail of a tool call is no prose, whether the heading path or the text says so
    let inside = served(
        "kayak May",
        session_row(Some("s / assistant / tool: Read"), text),
    );
    assert!(inside.is_none());
    let nested = "### tool: Read\n\nthe kayak trip was in May\n\n## user\n\nthanks\n";
    assert!(served("kayak May", session_row(Some("s / assistant"), nested)).is_none());
    // The head of the archive is no turn
    let head = "# kayak session\n\nmodel: kayak\n\n## user\n\nhello\n";
    assert!(served("kayak", session_row(Some("kayak session"), head)).is_none());
    // A chunk inside one long turn is that turn
    let (role, _) = served("kayak", session_row(Some("s / user"), "the kayak\n")).unwrap();
    assert_eq!(role, None);
}

#[test]
fn a_heading_that_repeats_the_title_is_not_shown_and_not_counted() {
    let mut hit = budget_hit(1, "raw session", "the kayak trip");
    hit.heading = Some("raw session".into());
    assert_eq!(hit.shown_heading(), None);
    assert_eq!(
        hit_tokens(&hit),
        chunk::count_tokens("raw session") + chunk::count_tokens("the kayak trip")
    );
    hit.heading = Some("raw session / Setup".into());
    assert_eq!(hit.shown_heading(), Some("raw session / Setup"));
    hit.heading = Some("raw sessions".into());
    assert_eq!(hit.shown_heading(), Some("raw sessions"));
    hit.heading = Some("Setup".into());
    assert_eq!(hit.shown_heading(), Some("Setup"));
    // A session's heading is its title and the turn its chunk starts in
    hit.path = "sessions/claude/2026-10/s.md".into();
    hit.heading = Some("raw session / user".into());
    assert_eq!(hit.shown_heading(), None);
    assert_eq!(
        hit_tokens(&hit),
        chunk::count_tokens("raw session") + chunk::count_tokens("the kayak trip")
    );
}

#[test]
fn session_hits_whose_archives_block_return_within_the_bound_without_evidence() {
    let (tree, files) = ten_sessions();
    let _fifos = Fifos::new(files);
    // Full detail reads the archives for the turns around each hit, a brief search reads none
    for (detail, skipped) in [("full", true), ("brief", false)] {
        let started = Instant::now();
        let filters = Filters {
            rerank: false,
            detailed: detailed(Some(detail), DEFAULT_LIMIT).unwrap(),
            ..Filters::default()
        };
        let hits = search(&tree.config, "blocked-render-term", &filters)
            .unwrap()
            .hits;
        assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
        assert_eq!(hits.len(), 10, "{:?}", paths(&hits));
        for hit in &hits {
            let evidence = hit.evidence.as_ref().unwrap();
            assert_eq!(evidence.skipped, skipped, "{}: {evidence:?}", hit.path);
            assert!(evidence.before.is_none() && evidence.after.is_none());
        }
    }
}

#[test]
fn a_chunk_offset_is_where_its_text_starts_in_the_file() {
    let tree = session_and_note();
    let conn = open_reader(&tree.config.index_db()).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT c.byte_start, c.text FROM chunks c JOIN docs d ON d.id = c.doc_id
             WHERE d.path LIKE 'sessions/%'",
        )
        .unwrap();
    let rows: Vec<(Option<i64>, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(rows.len() > 1, "{} chunks", rows.len());
    let file = fs::read(
        tree.config
            .index_db()
            .parent()
            .unwrap()
            .join("raw/claude/2026-10/sess.md"),
    )
    .unwrap();
    for (start, text) in rows {
        let start = usize::try_from(start.expect("an ingested chunk has an offset")).unwrap();
        assert!(file[start..].starts_with(text.as_bytes()), "{start}");
    }
}

#[test]
fn the_distilled_lookup_seeks_an_index_on_source() {
    let tree = session_and_note();
    let conn = open_reader(&tree.config.index_db()).unwrap();
    let (filter, _) = filter_sql(&Filters::default(), &Access::all());
    let mut stmt = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {}", distilled_sql(&filter)))
        .unwrap();
    let plan: Vec<String> = stmt
        .query_map(rusqlite::params!["a", "a#", "a$"], |row| {
            row.get::<_, String>(3)
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        !plan.iter().any(|step| step.starts_with("SCAN")),
        "{plan:?}"
    );
    assert!(
        plan.iter().any(|step| step.contains("docs_source")),
        "{plan:?}"
    );
}

/// `cargo test render_over_a_5_mb_session -- --ignored --nocapture`
#[test]
#[ignore = "a benchmark, it prints times"]
fn render_over_a_5_mb_session() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    fs::create_dir_all(&data).unwrap();
    write(
        &notes.join("journal/placeholder.md"),
        "# Hello\n\nplaceholder.\n",
    );
    write(
        &vault.join("global/live.md"),
        "---\nscope: global\n---\n\nplaceholder.\n",
    );
    let filler = "lorem ipsum dolor sit amet consectetur adipiscing elit ".repeat(20);
    let mut body = String::from(
        "---\nname: big\ntype: session\nscope: project\nproject: shop\nsource: \"claude:session/big\"\nagent: claude\n---\n",
    );
    let mut turn = 0;
    while body.len() < 5 * 1024 * 1024 {
        let role = if turn % 2 == 0 { "user" } else { "assistant" };
        let text = if turn == 2000 {
            "bench-render-term in the middle".to_string()
        } else {
            format!("turn{turn} {filler}")
        };
        let _ = write!(body, "\n## {role}\n\n{text}\n");
        turn += 1;
    }
    write(&data.join("raw/claude/2026-10/big.md"), &body);
    let config = config_for(&vault, &notes, &data);
    ingest::run(&config).unwrap();
    let time = |evidence: bool| {
        let filters = Filters {
            rerank: false,
            evidence,
            ..Filters::default()
        };
        search(&config, "bench-render-term", &filters).unwrap();
        let started = Instant::now();
        for _ in 0..5 {
            search(&config, "bench-render-term", &filters).unwrap();
        }
        started.elapsed() / 5
    };
    let off = time(false);
    let after = time(true);
    // A chunk with no offset reads the whole archive, as every session hit did before
    let conn = rusqlite::Connection::open(config.index_db()).unwrap();
    conn.execute("UPDATE chunks SET byte_start = NULL", [])
        .unwrap();
    let before = time(true);
    eprintln!(
        "5 MB session, search without evidence {off:?}, with evidence before {before:?}, after {after:?}"
    );
}

#[test]
fn the_token_budget_keeps_every_hit_and_shortens_the_ones_past_it() {
    let long = "word ".repeat(80);
    let hits = (1..=3).map(|n| budget_hit(n, "title", &long)).collect();
    let out = trim_budget(
        hits,
        50,
        &HashSet::new(),
        DETAILED_HITS,
        &mut Trace::start(Ask::default()),
    );
    assert_eq!(out.len(), 3);
    assert_eq!(out[0].snippet, long);
    for hit in &out[1..] {
        assert_eq!(chunk::count_tokens(&hit.snippet), BRIEF_TOKENS);
        assert!(long.starts_with(&hit.snippet), "{}", hit.snippet);
    }
}

#[test]
fn a_short_hit_starts_at_the_line_that_matched_and_loses_its_neighbouring_turns() {
    let filler = "we talked about the release plan for a while\n".repeat(20);
    let turn = |text: &str| SessionTurn {
        role: "user".into(),
        text: text.into(),
    };
    let mut hit = budget_hit(2, "title", &format!("{filler}The kayak trip was in May.\n"));
    hit.evidence = Some(Evidence {
        before: Some(turn("before")),
        after: Some(turn("after")),
        earlier: vec![turn("earlier")],
        later: vec![turn("later")],
        distilled: vec![Ref {
            id: "index:9".into(),
            path: "vault/kayak.md".into(),
            title: "Kayak".into(),
            kind: None,
        }],
        ..Evidence::default()
    });
    let mut first = budget_hit(1, "title", "the first hit");
    first.evidence.clone_from(&hit.evidence);
    let wanted = meaning_words("when was the kayak trip");
    let out = trim_budget(
        vec![first, hit],
        50,
        &wanted,
        DETAILED_HITS,
        &mut Trace::start(Ask::default()),
    );
    // A hit inside the budget keeps its turns, as every hit of a `detail: full` search has them
    let whole = out[0].evidence.as_ref().unwrap();
    assert!(whole.before.is_some() && whole.after.is_some());
    assert_eq!((whole.earlier.len(), whole.later.len()), (1, 1));
    assert_eq!(out[1].snippet, "…The kayak trip was in May.\n");
    let evidence = out[1].evidence.as_ref().unwrap();
    assert!(evidence.before.is_none() && evidence.after.is_none());
    assert!(evidence.earlier.is_empty() && evidence.later.is_empty());
    assert_eq!(evidence.distilled.len(), 1);
}

#[test]
fn ten_session_hits_all_come_back_at_most_180_tokens_over_the_budget() {
    // The worst top 10: a title of 50 tokens, more than its 120 characters hold in English,
    // on a best turn of 200, so 8 hits use the whole budget and 2 are served short
    let title = chunk::take_tokens(&"name ".repeat(80), 50);
    let turn = chunk::take_tokens(&"word ".repeat(300), TURN_TOKENS);
    let hits: Vec<Hit> = (1..=10).map(|n| budget_hit(n, &title, &turn)).collect();
    assert_eq!(hit_tokens(&hits[0]), 250);
    let out = trim_budget(
        hits,
        TOKEN_BUDGET,
        &HashSet::new(),
        DETAILED_HITS,
        &mut Trace::start(Ask::default()),
    );
    assert_eq!(out.len(), 10);
    let total: usize = out.iter().map(hit_tokens).sum();
    assert_eq!(total, TOKEN_BUDGET + 2 * (50 + BRIEF_TOKENS));
    // Ten hits with a title of 25 tokens: 8 whole, 2 short, under the budget
    let title = chunk::take_tokens(&"name ".repeat(80), 25);
    let hits = (1..=10).map(|n| budget_hit(n, &title, &turn)).collect();
    let out = trim_budget(
        hits,
        TOKEN_BUDGET,
        &HashSet::new(),
        DETAILED_HITS,
        &mut Trace::start(Ask::default()),
    );
    let total: usize = out.iter().map(hit_tokens).sum();
    assert_eq!(total, 8 * 225 + 2 * (25 + BRIEF_TOKENS));
}

#[test]
fn a_sub_agent_hit_names_its_parent_session_to_a_caller_that_may_read_it() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    fs::create_dir_all(&notes).unwrap();
    let session = |name: &str, title: &str, project: &str, extra: &str, said: &str| {
        write(
            &data.join(format!("raw/claude/2026-11/{name}.md")),
            &format!(
                "---\nname: {name}\ntitle: {title}\ntype: session\nscope: project\nproject: {project}\nstatus: active\nsource: \"claude:session/{name}\"\nagent: claude\n{extra}---\n\n# {title}\n\n## user\n\n{said}\n\n## assistant\n\ndone\n"
            ),
        );
    };
    session(
        "p1",
        "Review the parser",
        "shop",
        "",
        "review the parser please",
    );
    session(
        "agent-a1",
        "Read every line",
        "webapp",
        "parent: \"claude:session/p1\"\n",
        "the quokkasubagentword lives in the line reader",
    );
    let config = config_for(&vault, &notes, &data);
    ingest::run(&config).unwrap();
    let writer = Writer::open(&config).unwrap();
    let find = |access: &Access| {
        search_with(
            &config,
            &writer,
            "quokkasubagentword",
            &Filters::default(),
            access,
        )
        .unwrap()
        .hits
        .into_iter()
        .find(|hit| hit.path.ends_with("agent-a1.md"))
        .expect("the sub-agent is found")
    };

    let parent = find(&Access::all()).parent.expect("the parent is named");
    assert_eq!(
        (parent.path.as_str(), parent.title.as_str()),
        ("sessions/claude/2026-11/p1.md", "Review the parser")
    );
    // A caller that may not read the parent's project is not told of it
    let webapp = Acl::parse(
        "[client.agent]\ngrants = [{ scope = \"project\", project = \"webapp\", perm = \"read\" }]\n",
    )
    .unwrap()
    .access_for("agent");
    assert!(find(&webapp).parent.is_none());
}

#[test]
fn a_session_hit_carries_no_line_and_the_note_beside_it_does() {
    let tree = session_and_note();
    let hits = search(
        &tree.config,
        "session-archive-target-term",
        &Filters::default(),
    )
    .unwrap()
    .hits;
    let session = hits
        .iter()
        .find(|hit| hit.path.starts_with("sessions/"))
        .unwrap();
    assert_eq!(session.line, None);
    let served = served_json(session.clone()).unwrap();
    assert!(!served.contains("\"line\""), "{served}");
    let full = serde_json::to_string(session).unwrap();
    assert!(!full.contains("\"line\""), "{full}");

    let note = hits
        .iter()
        .find(|hit| hit.path == "vault/global/live.md")
        .unwrap();
    assert_eq!(note.line, Some(5));
    let served = served_json(note.clone()).unwrap();
    assert!(served.contains("\"line\":5"), "{served}");
}
