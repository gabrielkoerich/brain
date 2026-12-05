mod lanes;
mod queries;
mod rank;
mod sessions;
mod traced;

use std::cell::{Cell, RefCell};
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use std::{fs, thread};

use anyhow::Result;
use rusqlite::Connection;
use rusqlite::types::Value;

use crate::config::Config;
use crate::ml::device::Device;
use crate::ml::embed::{Embedder, HashEmbedder};
use crate::ml::gpu::Probe;
use crate::ml::rerank::Reranker;
use crate::read::search::evidence::RANKED_CHUNK_ONLY;
use crate::read::search::evidence::{SESSION_READ_CHUNKS, best_turns, turn_snippet};
use crate::read::search::lanes::{LANE_WORDS, LaneSwitch};
use crate::read::search::rank::{FILTERED, JOINED};
use crate::read::search::trace::{self, ListThreads};
use crate::read::search::{
    Candidate, Hit, LaneSetting, Pooled, SearchResponse, SessionChunk, detailed, meaning_words,
    search, search_with,
};
use crate::store::acl::Access;
use crate::store::db::{Apply, ApplyCx, ApplyOut, Chunk, Doc, Writer};
use crate::store::filters::{Ask, Asker, DEFAULT_LIMIT, Filters};
use crate::store::sqlite::{Db, open_reader};
use crate::testing::{BLOCKED, NO_WAIT};
use crate::text::props::Props;
use crate::{config, ml::embed, upkeep::ingest};

struct Tree {
    _dir: tempfile::TempDir,
    config: Config,
}

impl Tree {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let notes = dir.path().join("webapp").join("md");
        let data = dir.path().join("data");
        fs::create_dir_all(&data).unwrap();
        write(
            &vault.join("projects/shop/cafe.md"),
            "---\nname: cafe\ntitle: Café da manhã\nproject: shop\nscope: project\ntype: learning\n---\n\nTomei café com pão de queijo. Links to [[tenor/other]].\n",
        );
        write(
            &vault.join("projects/shop/context.md"),
            "---\nname: context\nproject: shop\nscope: project\n---\n\nThe helper `build_full_context` assembles the prompt.\n",
        );
        write(
            &vault.join("projects/tenor/other.md"),
            "---\nname: other\nproject: tenor\nscope: project\n---\n\nTomei café in another project. Back to [[shop/cafe]].\n",
        );
        write(
            &vault.join("global/archived.md"),
            "---\nname: archived\nscope: global\nstatus: archived\n---\n\nOld café note.\n",
        );
        write(
            &notes.join("journal/hello.md"),
            "---\ndate: 2026-10-01\n---\n\n# Hello\n\nTomei café no journal.\n",
        );
        let config = config_for(&vault, &notes, &data);
        ingest::run(&config).unwrap();
        Self { _dir: dir, config }
    }

    fn search(&self, query: &str) -> Vec<Hit> {
        search(&self.config, query, &Filters::default())
            .unwrap()
            .hits
    }
}

thread_local! {
    /// The lane setting of this thread's searches in place of the process's
    pub(super) static LANES: Cell<Option<LaneSetting>> = const { Cell::new(None) };
    /// How this thread's last search ran its lists
    static SPREAD: RefCell<Option<ListThreads>> = const { RefCell::new(None) };
}

pub(super) fn spread_was(lanes: &ListThreads) {
    SPREAD.with(|was| *was.borrow_mut() = Some(lanes.clone()));
}

/// Runs `run` with this thread's searches set to `switch`, and `LANE_WORDS` as the bound
fn with_switch<T>(switch: LaneSwitch, run: impl FnOnce() -> T) -> T {
    LANES.with(|lanes| {
        lanes.set(Some(LaneSetting {
            switch,
            words: LANE_WORDS,
        }));
    });
    let out = run();
    LANES.with(|lanes| lanes.set(None));
    out
}

/// How this thread's last search ran its lists
fn last_spread() -> ListThreads {
    SPREAD
        .with(|was| was.borrow().clone())
        .expect("a search ran")
}

/// Lanes of a search for `query` that wait for each other, up to `NO_WAIT`
pub(crate) struct Meet {
    query: String,
    /// Lanes that must have started before any goes on
    lanes: usize,
    /// The lanes also wait until the vector lists ran
    knn: bool,
    started: usize,
    knn_ran: bool,
    /// Lanes that gave up waiting
    missed: usize,
}

pub(crate) static MEET: Mutex<Option<Meet>> = Mutex::new(None);

static MET: Condvar = Condvar::new();

pub(crate) fn lane_starts(query: &str) {
    let mut meet = MEET.lock().unwrap();
    let Some(this) = meet.as_mut().filter(|meet| meet.query == query) else {
        return;
    };
    this.started += 1;
    MET.notify_all();
    let waiting = |meet: &mut Option<Meet>| {
        meet.as_ref()
            .is_some_and(|meet| meet.started < meet.lanes || (meet.knn && !meet.knn_ran))
    };
    let (mut meet, waited) = MET.wait_timeout_while(meet, NO_WAIT, waiting).unwrap();
    if waited.timed_out()
        && let Some(meet) = meet.as_mut()
    {
        meet.missed += 1;
    }
}

pub(crate) fn knn_ran(query: &str) {
    let mut meet = MEET.lock().unwrap();
    if let Some(meet) = meet.as_mut().filter(|meet| meet.query == query) {
        meet.knn_ran = true;
        MET.notify_all();
    }
}

/// The counters a lane's thread added, for the caller's thread
pub(crate) fn lane_counts() -> (usize, usize) {
    (FILTERED.with(Cell::get), JOINED.with(Cell::get))
}

pub(crate) fn add_lane_counts((filtered, joined): (usize, usize)) {
    FILTERED.with(|n| n.set(n.get() + filtered));
    JOINED.with(|n| n.set(n.get() + joined));
}

/// Searches `query` while its first `lanes` lists wait for each other and for the vector lists
fn meet(config: &Config, writer: &Writer, query: &str, lanes: usize) -> (Meet, Vec<Hit>) {
    let (meet, found) = meet_with(config, writer, query, lanes, &Filters::default());
    (meet, found.hits)
}

fn meet_with(
    config: &Config,
    writer: &Writer,
    query: &str,
    lanes: usize,
    filters: &Filters,
) -> (Meet, SearchResponse) {
    *MEET.lock().unwrap() = Some(Meet {
        query: query.into(),
        lanes,
        knn: true,
        started: 0,
        knn_ran: false,
        missed: 0,
    });
    let found = search_with(config, writer, query, filters, &Access::all());
    let meet = MEET.lock().unwrap().take().unwrap();
    let found = found.unwrap();
    assert_eq!(found.vectors, None);
    (meet, found)
}

/// Notes in both files, sessions, a title, a partial word and an identifier, all for one query
fn every_list() -> Tree {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    write(
        &vault.join("projects/shop/kayak.md"),
        "---\nname: kayak\ntitle: Kayak\nproject: shop\nscope: project\n---\n\nThe red kayak and the `kayak_paddle` live in the shed.\n",
    );
    write(
        &vault.join("projects/shop/shed.md"),
        "---\nname: shed\nproject: shop\nscope: project\n---\n\nThe shed holds kayaks, a red one among them.\n",
    );
    write(
        &vault.join("personal/trip.md"),
        "---\nname: trip\nscope: personal\n---\n\nMy red kayak trip took the kayak_paddle along.\n",
    );
    write(
        &notes.join("journal/2026-10-01.md"),
        "---\ndate: 2026-10-01\n---\n\n# Paddles\n\nBought a red kayak today.\n",
    );
    for n in 0..3 {
        write(
            &data.join(format!("raw/claude/2026-10/k{n}.md")),
            &format!(
                "---\nname: k{n}\ntitle: session {n}\ntype: session\nscope: project\nproject: shop\nstatus: active\nagent: claude\n---\n\n# session {n}\n\n## user\n\nwhere is the red kayak {n}\n\n## assistant\n\nthe kayak_paddle {n} and the red kayak sit in shed{n}\n"
            ),
        );
    }
    let config = config_for(&vault, &notes, &data);
    ingest::run(&config).unwrap();
    Tree { _dir: dir, config }
}

/// A list's name, its row count and its first rows
type ListTop = (String, usize, Vec<(String, i64)>);

fn config_for(vault: &Path, notes: &Path, data: &Path) -> Config {
    let text = format!(
        r#"
vault = "{}"
data_dir = "{}"
[[sources]]
name = "vault"
path = "{}"
glob = "**/*.md"
scope = "global"
read_only = false
[[sources]]
name = "notes"
path = "{}"
glob = "**/*.md"
scope = "personal"
read_only = true
url_template = "https://notes.example.com/{{path}}"
"#,
        vault.display(),
        data.display(),
        vault.display(),
        notes.display()
    );
    config::parse(&text).unwrap()
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn paths(hits: &[Hit]) -> Vec<String> {
    hits.iter().map(|hit| hit.path.clone()).collect()
}

fn notes_only(files: &[(&str, &str)]) -> Tree {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    fs::create_dir_all(&data).unwrap();
    write(
        &notes.join("journal/placeholder.md"),
        "---\ndate: 2026-10-01\n---\n\n# Hello\n\nplaceholder.\n",
    );
    for (rel, content) in files {
        write(&vault.join(rel), content);
    }
    let config = config_for(&vault, &notes, &data);
    ingest::run(&config).unwrap();
    Tree { _dir: dir, config }
}

fn operator_tree() -> Tree {
    notes_only(&[
        (
            "projects/work/a.md",
            "---\nname: a\nscope: global\ntags: [work]\nstatus: done\n---\n\nDeploy the service.\n\n## Next steps\n\nbrain ships friday\n\n- [ ] deploy docs\n",
        ),
        (
            "projects/work/b.md",
            "---\nname: b\nscope: global\nstatus: todo\n---\n\nDeploy again #work/ops here.\n\n## Intro\n\nbrain lives here\n\n## Next steps\n\nship it\n",
        ),
        (
            "projects/home/c.md",
            "---\nname: c\nscope: global\ntags: [work]\n---\n\nDeploy the shed.\n",
        ),
        (
            "notes/d.md",
            "---\nname: d\nscope: global\nstatus: done\n---\n\nDeploy elsewhere.\n",
        ),
    ])
}

fn sorted(hits: &[Hit]) -> Vec<String> {
    let mut out = paths(hits);
    out.sort();
    out
}

fn cand(chunk: i64, doc: i64) -> Candidate {
    Candidate {
        db: Db::Index,
        doc_id: doc,
        chunk_id: chunk,
        heading: None,
        snippet: String::new(),
        snippet_table: None,
        text: String::new(),
    }
}

/// `rarest` as it was when it counted every match of every word
fn rarest_by_full_counts(conn: &Connection, loose: &str, window: usize) -> String {
    let count = |expr: &str| -> usize {
        let n: i64 = conn
            .query_row(
                "SELECT count(*) FROM session_fts WHERE session_fts MATCH ?1",
                [expr],
                |row| row.get(0),
            )
            .unwrap();
        usize::try_from(n).unwrap()
    };
    if count(loose) <= window {
        return loose.to_string();
    }
    let mut counted: Vec<(usize, &str)> = loose
        .split(" OR ")
        .map(|term| (count(term), term))
        .collect();
    counted.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    let mut total = 0usize;
    let mut kept = Vec::new();
    for (n, term) in counted {
        if !kept.is_empty() && total.saturating_add(n) > window {
            break;
        }
        total = total.saturating_add(n);
        kept.push(term);
    }
    kept.join(" OR ")
}

/// A session long enough to split into several chunks, with `turn` in the middle
fn long_session(turn: &str) -> String {
    let filler = "lorem ipsum dolor sit amet consectetur adipiscing elit ".repeat(20);
    let mut body = String::from(
        "---\nname: sess\ntitle: raw session\ntype: session\nscope: project\nproject: shop\nstatus: active\nsource: \"claude:session/sess\"\nagent: claude\n---\n\n# raw session\n",
    );
    for i in 0..16 {
        let role = if i % 2 == 0 { "user" } else { "assistant" };
        let text = if i == 8 {
            turn.to_string()
        } else {
            format!("turn{i} {filler}")
        };
        let _ = write!(body, "\n## {role}\n\n{text}\n");
    }
    body
}

fn session_and_note() -> Tree {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    fs::create_dir_all(&data).unwrap();
    write(
        &notes.join("journal/placeholder.md"),
        "---\ndate: 2026-10-01\n---\n\n# Hello\n\nplaceholder.\n",
    );
    write(
        &vault.join("global/live.md"),
        "---\nscope: global\n---\n\nsession-archive-target-term in this note. Zebra padding unique to the live note.\n",
    );
    write(
        &vault.join("projects/shop/port.md"),
        "---\nname: port\nscope: project\nproject: shop\ntype: learning\nsource: \"claude:session/sess#L40-60\"\n---\n\nDistilled from the session.\n",
    );
    write(
        &data.join("raw/claude/2026-10/sess.md"),
        &long_session(
            "session-archive-target-term session-archive-target-term in this archive. Alpha padding unique to the raw session.",
        ),
    );
    let config = config_for(&vault, &notes, &data);
    ingest::run(&config).unwrap();
    Tree { _dir: dir, config }
}

/// Five sessions whose turn `at` matches `kayak red`, each between turns about something else
fn kayak_hits(at: usize) -> Vec<Hit> {
    kayak_hits_with(at, &Filters::default())
}

fn kayak_hits_with(at: usize, filters: &Filters) -> Vec<Hit> {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    fs::create_dir_all(&notes).unwrap();
    // Five sessions match the kayak, each between turns about something else
    for n in 0..5 {
        let mut body = format!(
            "---\nname: s{n}\ntitle: session {n}\ntype: session\nscope: project\nproject: shop\nstatus: active\nagent: claude\n---\n\n# session {n}\n"
        );
        for i in 0..9 {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            // Words of its own in every turn, so the near-duplicate check keeps each session
            let topic = ["garden", "piano", "taxes", "football", "bakery"][n];
            let text = if i == at {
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

    search(&config, "kayak red", filters).unwrap().hits
}

/// Serves as before the session was read while it lives, and counts the reads from zero
struct RankedChunkOnly;

impl RankedChunkOnly {
    fn new() -> Self {
        RANKED_CHUNK_ONLY.with(|only| only.set(true));
        Self
    }
}

impl Drop for RankedChunkOnly {
    fn drop(&mut self) {
        RANKED_CHUNK_ONLY.with(|only| only.set(false));
    }
}

/**
 * One session of several chunks. Its first chunk holds the words of `zanzibar paddle kayak` 30
 * times in a tool call, so it ranks, and only `kayak` in a turn. After `fillers` turns of about
 * 200 tokens, the turn that says all three sits in a later chunk
 **/
fn far_turn_session(fillers: usize) -> Tree {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    fs::create_dir_all(&notes).unwrap();
    let filler = "lorem ipsum dolor sit amet consectetur adipiscing elit ".repeat(20);
    let dump = "zanzibar paddle kayak ".repeat(30);
    let mut body = format!(
        "---\nname: far\ntitle: far session\ntype: session\nscope: project\nproject: shop\nstatus: active\nagent: claude\n---\n\n# far session\n\n## user\n\nwhere did the kayak go\n\n## assistant\n\nI will look at the inventory.\n\n### tool: Read\n\n```\n{dump}\n```\n"
    );
    for i in 0..fillers {
        let role = if i % 2 == 0 { "user" } else { "assistant" };
        let _ = write!(body, "\n## {role}\n\nfar{i} {filler}\n");
    }
    body.push_str(
        "\n## user\n\nthe zanzibar paddle for the kayak is in the shed\n\n## assistant\n\nnoted at the far end\n",
    );
    write(&data.join("raw/claude/2026-10/far.md"), &body);
    let config = config_for(&vault, &notes, &data);
    ingest::run(&config).unwrap();
    Tree { _dir: dir, config }
}

fn far_hit(tree: &Tree) -> Hit {
    full_detail(tree, "zanzibar paddle kayak")
        .into_iter()
        .find(|hit| hit.path == "sessions/claude/2026-10/far.md")
        .expect("the session is found")
}

/// The session read before it chose its chunks from the index, kept to compare against
fn session_chunks_reading_every_text(
    conn: &Connection,
    row: &Pooled,
    access: &Access,
) -> Vec<(i64, Option<String>, String, i64)> {
    let (grant, grant_args) = access.sql();
    let reach = SESSION_READ_CHUNKS - 1;
    let sql = format!(
        "SELECT c.id, c.heading, c.text, c.byte_start
         FROM (SELECT ordinal AS at FROM chunks WHERE id = ?1) hit, chunks c
         JOIN docs d ON d.id = c.doc_id
         WHERE c.doc_id = ?2 AND c.ordinal BETWEEN hit.at - {reach} AND hit.at + {reach}{grant}
         ORDER BY abs(c.ordinal - hit.at), c.ordinal LIMIT {SESSION_READ_CHUNKS}"
    );
    let mut args = vec![Value::Integer(row.chunk_id), Value::Integer(row.doc_id)];
    args.extend(grant_args.into_iter().map(Value::Text));
    let rows: Vec<(i64, Option<String>, String, Option<i64>)> = conn
        .prepare(&sql)
        .unwrap()
        .query_map(rusqlite::params_from_iter(args.iter()), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let mut chunks = Vec::new();
    for (id, heading, text, start) in rows {
        let Some(start) = start else {
            return Vec::new();
        };
        chunks.push((id, heading, text, start));
    }
    chunks.sort_by_key(|chunk| chunk.3);
    chunks
}

fn session_chunk(id: i64, start: i64, text: &str) -> SessionChunk {
    SessionChunk {
        id,
        heading: None,
        text: text.into(),
        start,
    }
}

/// `count` sessions of 9 turns. Turns 2 and 8 of each match `kayak red`, six turns apart
fn two_turn_sessions(count: usize) -> Tree {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    fs::create_dir_all(&notes).unwrap();
    for n in 0..count {
        let mut body = format!(
            "---\nname: s{n}\ntitle: session {n}\ntype: session\nscope: project\nproject: shop\nstatus: active\nagent: claude\n---\n\n# session {n}\n"
        );
        for i in 0..9 {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            // Words of its own in every turn, so the near-duplicate check keeps each session
            let text = match i {
                1 => format!("kayak number {n} was red and it was bought for trip{n}"),
                7 => format!("the red kayak {n} sits in the shed behind house{n}"),
                _ => format!("topic{n}x{i}a topic{n}x{i}b topic{n}x{i}c topic{n}x{i}d"),
            };
            let _ = write!(body, "\n## {role}\n\n{text}\n");
        }
        write(&data.join(format!("raw/claude/2026-10/s{n}.md")), &body);
    }
    let config = config_for(&vault, &notes, &data);
    ingest::run(&config).unwrap();
    Tree { _dir: dir, config }
}

/// Embeds each window of a text as the real embedder does, with the vector `HashEmbedder` gives
struct WindowEmbedder(HashEmbedder);

impl Embedder for WindowEmbedder {
    fn model_name(&self) -> &str {
        self.0.model_name()
    }

    fn dim(&self) -> i32 {
        self.0.dim()
    }

    fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<i8>>> {
        texts
            .iter()
            .map(|text| {
                let starts = embed::window_starts(text);
                let ends = starts.iter().skip(1).copied().chain([text.len()]);
                let windows: Vec<String> = starts
                    .iter()
                    .zip(ends)
                    .map(|(&from, to)| text[from..to].to_string())
                    .collect();
                Ok(self.0.embed(&windows)?.concat())
            })
            .collect()
    }
}

/// The hits of a search with full detail, which serves the turns around every hit and no pick
fn full_detail(tree: &Tree, query: &str) -> Vec<Hit> {
    let filters = Filters {
        detailed: detailed(Some("full"), DEFAULT_LIMIT).unwrap(),
        ..Filters::default()
    };
    search(&tree.config, query, &filters).unwrap().hits
}

fn session_row(heading: Option<&str>, text: &str) -> Pooled {
    let mut row = pooled("sessions/claude/2026-10/s.md", 1, text);
    row.heading = heading.map(str::to_string);
    row
}

/// The speaker and the snippet of the row's best turn
fn served(query: &str, row: Pooled) -> Option<(Option<&'static str>, String)> {
    let rows = [row];
    let (_, turn) = best_turns(query, &rows).1.remove(0)?;
    let wanted = meaning_words(query);
    Some((
        turn.role,
        turn_snippet(&rows[0].text, &turn, query, &wanted),
    ))
}

/// Replaces each file with a FIFO, which blocks a reader until something opens it for writing
struct Fifos(Vec<PathBuf>);

impl Fifos {
    fn new(files: Vec<PathBuf>) -> Self {
        for file in &files {
            fs::remove_file(file).unwrap();
            let made = Command::new("mkfifo").arg(file).status();
            assert!(made.unwrap().success());
        }
        Self(files)
    }
}

impl Drop for Fifos {
    fn drop(&mut self) {
        // A writer on each FIFO ends the reads that wait on it
        for file in &self.0 {
            let _ = OpenOptions::new().read(true).write(true).open(file);
        }
    }
}

fn ten_sessions() -> (Tree, Vec<PathBuf>) {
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
    let files: Vec<PathBuf> = (0..10)
        .map(|i| {
            let file = data.join(format!("raw/claude/2026-10/s{i}.md"));
            write(
                &file,
                &long_session(&format!(
                    "blocked-render-term {}",
                    (0..300)
                        .map(|j| format!("word{i}x{j}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                )),
            );
            file
        })
        .collect();
    let config = config_for(&vault, &notes, &data);
    ingest::run(&config).unwrap();
    (Tree { _dir: dir, config }, files)
}

fn budget_hit(n: usize, title: &str, snippet: &str) -> Hit {
    Hit {
        id: format!("index:{n}"),
        chunk_id: 0,
        path: format!("vault/{n}.md"),
        title: title.into(),
        doc_type: "doc".into(),
        scope: "global".into(),
        project: None,
        status: "active".into(),
        heading: None,
        snippet: snippet.into(),
        score: 1.0,
        url: None,
        date: None,
        line: None,
        evidence: None,
        role: None,
        parent: None,
        reruns: 0,
    }
}

fn pooled(path: &str, chunk_id: i64, text: &str) -> Pooled {
    Pooled {
        db: Db::Index,
        doc_id: chunk_id,
        chunk_id,
        score: 1.0,
        path: path.into(),
        title: path.into(),
        doc_type: "note".into(),
        scope: "global".into(),
        project: None,
        status: "active".into(),
        heading: None,
        snippet: text.into(),
        snippet_table: None,
        text: text.into(),
        updated: None,
        parent: None,
        reruns: 0,
    }
}

fn upsert_note(writer: &Writer, path: &str, text: &str) {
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
                text: text.to_string(),
                start: None,
            }],
            vec![],
        )
        .unwrap();
}

fn wait_for_vectors(index: &Path, n: i64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let conn = open_reader(index).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM vectors WHERE model = ?1",
                ["test-model"],
                |row| row.get(0),
            )
            .unwrap();
        if count == n {
            return;
        }
        assert!(Instant::now() < deadline, "only {count} of {n} vectors");
        thread::sleep(Duration::from_millis(10));
    }
}

fn embedded(docs: &[(&str, &str)]) -> (tempfile::TempDir, Config, Writer) {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&vault).unwrap();
    fs::create_dir_all(&notes).unwrap();
    let config = config_for(&vault, &notes, &data);
    let embedder = HashEmbedder::new("test-model", 16, Device::Cpu);
    let writer = Writer::spawn_with(
        &config.index_db(),
        &config.personal_db(),
        Some(Box::new(embedder)),
        None,
        None,
    )
    .unwrap();
    for (path, text) in docs {
        upsert_note(&writer, path, text);
    }
    wait_for_vectors(
        &config.index_db(),
        i64::try_from(docs.len()).expect("doc count fits i64"),
    );
    (dir, config, writer)
}

/// Embeds documents at once and holds every query embed until released, or for 10 s
struct StuckQuery {
    inner: HashEmbedder,
    release: Arc<AtomicBool>,
}

impl Embedder for StuckQuery {
    fn model_name(&self) -> &str {
        self.inner.model_name()
    }

    fn dim(&self) -> i32 {
        self.inner.dim()
    }

    fn embed(&mut self, texts: &[String]) -> anyhow::Result<Vec<Vec<i8>>> {
        self.inner.embed(texts)
    }

    fn embed_query(&mut self, text: &str) -> anyhow::Result<Vec<i8>> {
        let deadline = Instant::now() + BLOCKED;
        while !self.release.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        self.inner.embed_query(text)
    }
}

/// Embeds documents and fails every query embed
struct NoQuery(HashEmbedder);

impl Embedder for NoQuery {
    fn model_name(&self) -> &str {
        self.0.model_name()
    }

    fn dim(&self) -> i32 {
        self.0.dim()
    }

    fn embed(&mut self, texts: &[String]) -> anyhow::Result<Vec<Vec<i8>>> {
        self.0.embed(texts)
    }

    fn embed_query(&mut self, _text: &str) -> anyhow::Result<Vec<i8>> {
        anyhow::bail!("the model is gone")
    }
}

/// Frees the stuck embedder when the test ends or panics, so the writer can stop
struct Release(Arc<AtomicBool>);

impl Drop for Release {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Embeds queries at once and holds every chunk embed until released, or for `BLOCKED`
struct StuckChunks {
    inner: HashEmbedder,
    release: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl Embedder for StuckChunks {
    fn model_name(&self) -> &str {
        self.inner.model_name()
    }

    fn dim(&self) -> i32 {
        self.inner.dim()
    }

    fn embed(&mut self, texts: &[String]) -> anyhow::Result<Vec<Vec<i8>>> {
        let deadline = Instant::now() + BLOCKED;
        while Instant::now() < deadline
            && !self.release.load(Ordering::SeqCst)
            && !self.stop.load(Ordering::SeqCst)
        {
            thread::sleep(Duration::from_millis(5));
        }
        self.inner.embed(texts)
    }

    fn embed_query(&mut self, text: &str) -> anyhow::Result<Vec<i8>> {
        self.inner.embed_query(text)
    }

    fn bind_stop(&mut self, stop: Arc<AtomicBool>) {
        self.stop = stop;
    }
}

fn stuck_writer(release: &Arc<AtomicBool>) -> (tempfile::TempDir, Config, Writer) {
    embedding_writer(Box::new(StuckQuery {
        inner: HashEmbedder::new("test-model", 16, Device::Cpu),
        release: Arc::clone(release),
    }))
}

fn embedding_writer(embedder: Box<dyn Embedder>) -> (tempfile::TempDir, Config, Writer) {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("webapp").join("md");
    let data = dir.path().join("data");
    for path in [&data, &vault, &notes] {
        fs::create_dir_all(path).unwrap();
    }
    let config = config_for(&vault, &notes, &data);
    let writer = Writer::spawn_with(
        &config.index_db(),
        &config.personal_db(),
        Some(embedder),
        None,
        None,
    )
    .unwrap();
    upsert_note(&writer, "vault/slow.md", "backlogprobe lives in this note");
    wait_for_vectors(&config.index_db(), 1);
    (dir, config, writer)
}

pub(crate) static FTS_STARTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Holds each query embed until a search starts full-text for that query, or for `NO_WAIT`
struct AfterFts {
    inner: HashEmbedder,
    saw: Arc<AtomicBool>,
}

impl Embedder for AfterFts {
    fn model_name(&self) -> &str {
        self.inner.model_name()
    }

    fn dim(&self) -> i32 {
        self.inner.dim()
    }

    fn embed(&mut self, texts: &[String]) -> anyhow::Result<Vec<Vec<i8>>> {
        self.inner.embed(texts)
    }

    fn embed_query(&mut self, text: &str) -> anyhow::Result<Vec<i8>> {
        let deadline = Instant::now() + NO_WAIT;
        while Instant::now() < deadline {
            if FTS_STARTS.lock().unwrap().iter().any(|seen| seen == text) {
                self.saw.store(true, Ordering::SeqCst);
                break;
            }

            thread::sleep(Duration::from_millis(1));
        }
        self.inner.embed_query(text)
    }
}

/// Holds the writer for up to 10 s, or until released
struct Stall(Arc<AtomicBool>);

impl Apply for Stall {
    fn apply(self: Box<Self>, _cx: &ApplyCx<'_>) -> ApplyOut {
        let deadline = Instant::now() + BLOCKED;
        while !self.0.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        ApplyOut {
            result: Err(anyhow::anyhow!("stall")),
            embeds: Vec::new(),
            changed: false,
        }
    }
}

type StallHook = Arc<Mutex<Option<(Writer, Arc<AtomicBool>)>>>;

/// Answers the query embed at once, then queues a stall as the writer's next command
struct StallAfterQuery {
    inner: HashEmbedder,
    hook: StallHook,
}

impl Embedder for StallAfterQuery {
    fn model_name(&self) -> &str {
        self.inner.model_name()
    }

    fn dim(&self) -> i32 {
        self.inner.dim()
    }

    fn embed(&mut self, texts: &[String]) -> anyhow::Result<Vec<Vec<i8>>> {
        self.inner.embed(texts)
    }

    fn embed_query(&mut self, text: &str) -> anyhow::Result<Vec<i8>> {
        if let Some((writer, release)) = self.hook.lock().unwrap().take() {
            writer.apply_nowait(Box::new(Stall(release)))?;
        }
        self.inner.embed_query(text)
    }
}

/// Frees the stall and drops the writer clone the embedder holds, so the writer can stop
struct Unstall(Arc<AtomicBool>, StallHook);

impl Drop for Unstall {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
        self.1.lock().unwrap().take();
    }
}

fn wait_for_count(index: &Path, sql: &str, want: i64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let conn = open_reader(index).unwrap();
        let count: i64 = conn.query_row(sql, [], |row| row.get(0)).unwrap();
        if count == want {
            return;
        }
        assert!(Instant::now() < deadline, "{sql} is {count}, not {want}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn upsert_chunks(writer: &Writer, path: &str, status: &str, texts: Vec<String>) {
    let chunks = texts
        .into_iter()
        .zip(0..)
        .map(|(text, ordinal)| Chunk {
            ordinal,
            heading: None,
            text,
            start: None,
        })
        .collect();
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
                status: status.into(),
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
        .unwrap();
}

fn bare_writer(config: &Config) -> Writer {
    Writer::spawn_with(&config.index_db(), &config.personal_db(), None, None, None).unwrap()
}

fn empty_config() -> (tempfile::TempDir, Config) {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(dir.path().join("vault")).unwrap();
    fs::create_dir_all(dir.path().join("notes")).unwrap();
    let config = config_for(&dir.path().join("vault"), &dir.path().join("notes"), &data);
    (dir, config)
}

struct NearEmbedder;

impl Embedder for NearEmbedder {
    fn model_name(&self) -> &'static str {
        "near-model"
    }

    fn dim(&self) -> i32 {
        8
    }

    fn embed(&mut self, texts: &[String]) -> anyhow::Result<Vec<Vec<i8>>> {
        Ok(texts
            .iter()
            .map(|text| {
                if text.contains("VECTORNEAR") {
                    vec![20i8; 8]
                } else {
                    vec![20, -20, 0, 0, 0, 0, 0, 0]
                }
            })
            .collect())
    }
}

fn wait_model(index: &Path, model: &str, n: i64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let conn = open_reader(index).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM vectors WHERE model = ?1",
                [model],
                |row| row.get(0),
            )
            .unwrap();
        if count == n {
            return;
        }
        assert!(Instant::now() < deadline, "only {count} of {n} vectors");
        thread::sleep(Duration::from_millis(10));
    }
}

struct LastWins;

impl Reranker for LastWins {
    fn score(&mut self, _query: &str, docs: &[String]) -> anyhow::Result<Vec<f32>> {
        let n = docs.len();
        Ok((0..n).map(|i| if i + 1 == n { 1.0 } else { 0.0 }).collect())
    }
}

struct CountingReranker {
    calls: Arc<AtomicUsize>,
}

impl Reranker for CountingReranker {
    fn score(&mut self, _query: &str, docs: &[String]) -> anyhow::Result<Vec<f32>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(vec![0.5; docs.len()])
    }
}

struct SlowReranker {
    stop: Arc<AtomicBool>,
    delay: Duration,
}

impl SlowReranker {
    fn new(delay: Duration) -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            delay,
        }
    }
}

impl Reranker for SlowReranker {
    fn bind_stop(&mut self, stop: Arc<AtomicBool>) {
        self.stop = stop;
    }

    fn score(&mut self, _query: &str, docs: &[String]) -> anyhow::Result<Vec<f32>> {
        let deadline = Instant::now() + self.delay;
        while Instant::now() < deadline {
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(vec![1.0; docs.len()])
    }
}

fn writer_with(tree: &Tree, reranker: Box<dyn Reranker>, gpu: Option<Probe>) -> Writer {
    Writer::spawn_with(
        &tree.config.index_db(),
        &tree.config.personal_db(),
        None,
        Some(reranker),
        gpu,
    )
    .unwrap()
}

fn traced() -> Filters {
    Filters {
        debug: Ask {
            rows: Some(trace::TOP),
            lists: None,
            caller: Asker::Cli,
        },
        ..Filters::default()
    }
}

/// What a caller reads of the hits, in order. The score moves with the clock through recency
fn hits_read(found: &SearchResponse) -> Vec<(String, i64, String)> {
    found
        .hits
        .iter()
        .map(|hit| (hit.path.clone(), hit.chunk_id, hit.snippet.clone()))
        .collect()
}

fn log_lines(path: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("each line is one JSON object"))
        .collect()
}
