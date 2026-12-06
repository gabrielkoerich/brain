//! `brain eval judge --loop`: the reader reads the served hits of the first search, then may
//! search again or `get` a range from a running brain, up to a step limit, before it answers

use std::collections::HashMap;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use serde_json::Value;

use super::{Caller, Case, Step, served, tools_read};
use crate::config::SESSIONS;
use crate::eval::locomo::TOP_K;
use crate::read::search::{Part, served_json};
use crate::serve::http::{remote_get_within, remote_search_within};
use crate::store::filters::Filters;
use crate::text::chunk;
use crate::vault::session::unreachable;

/// How long one search or get on the running brain may take
pub const SERVER_TIMEOUT: Duration = Duration::from_secs(10);
/// Reader calls per question when `--steps` is not given, the answer included
pub const STEPS: usize = 4;

const LOOP_PROMPT: &str = "You answer a question about a long conversation between two people from \
a search over its sessions. Below are the hits of a first search and what each later call returned. \
Each hit has an id such as h3. Reply with one line, one of:\n\
SEARCH: <query> to search the sessions again\n\
GET: <id> to read the whole session of a hit, or GET: <id> turns=40-60 to read only those turns\n\
ANSWER: <answer> to answer in a few words\n\
Each session has its date and time. Resolve a relative date such as \"yesterday\" or \"last week\" \
against the date of the session it appears in. When the results do not state the answer but support \
a conclusion, answer with that conclusion. Use only what the results say. Answer \"unknown\" only \
when nothing in them bears on the question.";

/// The running brain the loop's later searches and gets go to
pub struct Loop<'a> {
    pub url: &'a str,
    pub token: &'a str,
    /// Reader calls per question, the answer included
    pub steps: usize,
    /// How long one search or get may take before the run ends with an error
    pub timeout: Duration,
}

/// What a question's loop read and how it ended
#[derive(Debug, Default)]
pub(super) struct Looped {
    /// `None` when the reader used every step without an answer
    pub answer: Option<String>,
    /// Reader calls
    pub steps: usize,
    pub searches: usize,
    pub gets: usize,
    /// cl100k tokens of every search and get result the reader read
    pub tokens: usize,
    pub wall_ms: u64,
    pub calls: Vec<Step>,
}

/// Why a loop stopped before an answer
pub(super) enum Stop {
    /// The reader's command failed, which fails this question alone
    Reader(anyhow::Error),
    /// The running brain failed or ran past its bound, which ends the run
    Server(anyhow::Error),
}

/// One reply of the reader
#[derive(Debug, PartialEq, Eq)]
enum Move {
    Search(String),
    Get {
        hit: String,
        lines: Option<String>,
        turns: Option<String>,
    },
    Answer(String),
}

/// Short ids for the hits the reader sees, h1, h2 and on in the order they are first served. An
/// index id changes between two runs that serve the same hits, which would miss the reply cache
#[derive(Default)]
struct Labels {
    ids: Vec<String>,
    by_id: HashMap<String, usize>,
}

impl Labels {
    fn label(&mut self, id: &str) -> String {
        let at = if let Some(at) = self.by_id.get(id) {
            *at
        } else {
            self.ids.push(id.to_string());
            self.by_id.insert(id.to_string(), self.ids.len());
            self.ids.len()
        };
        format!("h{at}")
    }

    fn id(&self, label: &str) -> Option<&str> {
        let at: usize = label.trim().trim_start_matches(['h', 'H']).parse().ok()?;
        self.ids.get(at.checked_sub(1)?).map(String::as_str)
    }

    /// The served JSON with the hit's id swapped for its label and without its score
    fn relabel(&mut self, served: &str) -> String {
        let Ok(Value::Object(mut hit)) = serde_json::from_str::<Value>(served) else {
            return served.to_string();
        };
        hit.shift_remove("score");
        if let Some(Value::String(id)) = hit.get("id") {
            let label = self.label(&id.clone());
            hit.insert("id".to_string(), Value::String(label));
        }
        Value::Object(hit).to_string()
    }
}

impl Caller<'_> {
    /// Runs the reader until it answers or uses `steps` calls. The tokens count each result as it
    /// is served, with its score and index id, like the `--served` mode
    pub(super) fn read_loop(&self, question: &Case, looped: &Loop<'_>) -> Result<Looped, Stop> {
        let started = Instant::now();
        let mut labels = Labels::default();
        let first: Vec<String> = question
            .hits
            .iter()
            .filter_map(|hit| hit.served.as_deref())
            .map(|hit| labels.relabel(hit))
            .collect();
        let mut out = Looped {
            searches: 1,
            tokens: chunk::count_tokens(&served(&question.hits)),
            ..Looped::default()
        };
        let mut results = vec![format!("[{}]", first.join(","))];
        let filters = Filters {
            project: Some((self.project)(&question.conversation)),
            source: Some(SESSIONS.to_string()),
            limit: TOP_K,
            ..Filters::default()
        };
        while out.steps < looped.steps {
            out.steps += 1;
            let left = looped.steps - out.steps;
            let prompt = loop_prompt(question, &results, left);
            let (reply, step) = self.ask(self.command, &prompt).map_err(Stop::Reader)?;
            out.calls.push(step);
            let (call, result) = match parse(&reply) {
                Move::Answer(answer) => {
                    out.answer = Some(answer);
                    break;
                }
                // The last call asked for more, so the reader never sees what it would return
                _ if left == 0 => break,
                Move::Search(query) => {
                    out.searches += 1;
                    let found = remote_search_within(
                        looped.url,
                        looped.token,
                        &query,
                        &filters,
                        looped.timeout,
                    )
                    .with_context(|| format!("search {} for {query:?}", looped.url))
                    .map_err(Stop::Server)?;
                    let mut raw = Vec::new();
                    let mut shown = Vec::new();
                    for hit in found.hits {
                        let json = served_json(hit).map_err(Stop::Server)?;
                        shown.push(labels.relabel(&json));
                        raw.push(json);
                    }
                    out.tokens += chunk::count_tokens(&format!("[{}]\n\n", raw.join(",")));
                    (format!("SEARCH: {query}"), format!("[{}]", shown.join(",")))
                }
                Move::Get { hit, lines, turns } => {
                    out.gets += 1;
                    let mut call = format!("GET: {hit}");
                    for (key, value) in [("lines", &lines), ("turns", &turns)] {
                        if let Some(value) = value {
                            let _ = write!(call, " {key}={value}");
                        }
                    }
                    let result = match labels.id(&hit) {
                        None => format!("error: no hit has the id {hit}"),
                        Some(id) => {
                            let part = Part {
                                section: None,
                                lines: lines.as_deref(),
                                turns: turns.as_deref(),
                            };
                            match remote_get_within(
                                looped.url,
                                looped.token,
                                id,
                                part,
                                looped.timeout,
                            ) {
                                Ok(note) => {
                                    let json = serde_json::to_string(&note)
                                        .map_err(|err| Stop::Server(err.into()))?;
                                    out.tokens += chunk::count_tokens(&json);
                                    labels.relabel(&json)
                                }
                                Err(err) if unreachable(&err) => {
                                    return Err(Stop::Server(
                                        err.context(format!("get {id} from {}", looped.url)),
                                    ));
                                }
                                // A range past the end or a wrong id is the reader's to fix
                                Err(err) => format!("error: {err:#}"),
                            }
                        }
                    };
                    (call, result)
                }
            };
            results.push(format!("{call}\n\n{result}"));
        }
        out.wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(out)
    }
}

fn loop_prompt(question: &Case, results: &[String], left: usize) -> String {
    let last = if left == 0 {
        "This is your last call, so reply with ANSWER.".to_string()
    } else {
        format!("You may make {left} more calls after this one.")
    };
    format!(
        "{LOOP_PROMPT}\n\n{}\n\nSEARCH: {}\n\n{}\n\n{last}\n\nQuestion: {}",
        tools_read(),
        question.question,
        results.join("\n\n"),
        question.question
    )
}

/// The first line that names a move. A reply that names none is the answer, since a reader often
/// answers without the prefix
fn parse(reply: &str) -> Move {
    for line in reply.lines() {
        let line = line.trim().trim_start_matches(['*', '`', '-', ' ']);
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let rest = rest.trim().trim_matches(['*', '`']).trim();
        match key
            .trim()
            .trim_end_matches(['*', '`'])
            .to_ascii_uppercase()
            .as_str()
        {
            "ANSWER" => return Move::Answer(rest.to_string()),
            "SEARCH" if !rest.is_empty() => return Move::Search(rest.to_string()),
            "GET" if !rest.is_empty() => {
                let mut words = rest.split_whitespace();
                let hit = words
                    .next()
                    .unwrap_or_default()
                    .trim_matches(|c: char| !c.is_ascii_alphanumeric())
                    .to_string();
                let (mut lines, mut turns) = (None, None);
                for word in words {
                    if let Some(range) = word.strip_prefix("lines=") {
                        lines = Some(range.to_string());
                    } else if let Some(range) = word.strip_prefix("turns=") {
                        turns = Some(range.to_string());
                    }
                }
                return Move::Get { hit, lines, turns };
            }
            _ => {}
        }
    }
    Move::Answer(reply.trim().to_string())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    use super::*;
    use crate::eval::judge::{Args, Part as Split, Verdicts, run, table};
    use crate::eval::protocol::Protocol;
    use crate::read::search::SearchResponse;
    use crate::testing::{BLOCKED, NO_WAIT};

    /// A brain that answers each request line with `reply`, or holds the request for `BLOCKED`
    /// when it gives `None`. It stops when the test drops it, also on a panic
    struct Stub {
        base: String,
        seen: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
    }

    impl Drop for Stub {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    fn stub(reply: impl Fn(&str) -> Option<String> + Send + 'static) -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (log, halt) = (Arc::clone(&seen), Arc::clone(&stop));
        thread::spawn(move || {
            while !halt.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(NO_WAIT)).unwrap();
                let mut raw = Vec::new();
                let mut chunk = [0_u8; 4096];
                while !String::from_utf8_lossy(&raw).contains("\r\n\r\n") {
                    let n = stream.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break;
                    }

                    raw.extend_from_slice(&chunk[..n]);
                }
                let line = String::from_utf8_lossy(&raw)
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_string();
                log.lock().unwrap().push(line.clone());
                let Some(body) = reply(&line) else {
                    let held = Instant::now();
                    while !halt.load(Ordering::SeqCst) && held.elapsed() < BLOCKED {
                        thread::sleep(Duration::from_millis(5));
                    }
                    continue;
                };
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        Stub { base, seen, stop }
    }

    /// What `/api/search` returns for one session hit
    fn found(id: &str, snippet: &str) -> String {
        serde_json::json!({"reranked": true, "hits": [{
            "id": id,
            "path": "sessions/locomo/2023-05/conv-1-s2.md",
            "title": "s2",
            "type": "session",
            "scope": "project",
            "project": "locomo-conv-1",
            "status": "active",
            "heading": null,
            "snippet": snippet,
            "score": 0.5,
            "url": null,
        }]})
        .to_string()
    }

    const FIRST: &str =
        r#"{"id":"index:1","title":"s1","snippet":"we went on a trip","score":0.9}"#;

    fn report(dir: &Path) -> PathBuf {
        let report = dir.join("report.json");
        fs::write(
            &report,
            serde_json::json!({"answers": [{
                "conversation": "conv-1",
                "question": "What boat?",
                "answer": "kayak",
                "category": 4,
                "hits": [{"path": "sessions/locomo/2023-05/conv-1-s1.md", "title": "s1", "text": "a chunk", "served": FIRST}],
            }]})
            .to_string(),
        )
        .unwrap();
        report
    }

    /// A reader that runs `body`, a `case` on the prompt, and counts its calls
    fn agent(dir: &Path, body: &str) -> String {
        let script = dir.join("agent.sh");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho x >> {}\ncase \"$1\" in\n{body}\nesac\n",
                dir.join("calls").display()
            ),
        )
        .unwrap();
        format!("sh {}", script.display())
    }

    fn judge(
        report: &Path,
        command: &str,
        url: &str,
        steps: usize,
        timeout: Duration,
    ) -> Result<Verdicts> {
        run(&Args {
            report,
            protocol: Protocol::Brain,
            command,
            judge_command: None,
            out: None,
            cache: None,
            state: None,
            all: true,
            jobs: 1,
            served: false,
            two_step: false,
            search_loop: Some(Loop {
                url,
                token: "t",
                steps,
                timeout,
            }),
            part: Split::All,
            base: None,
            debug: None,
        })
    }

    #[test]
    fn a_reader_that_searches_once_more_answers_from_both_searches() {
        let dir = tempfile::tempdir().unwrap();
        let server = stub(|line| {
            line.starts_with("GET /api/search")
                .then(|| found("index:9", "Melanie bought a red kayak"))
        });
        let command = agent(
            dir.path(),
            "  *'Gold answer'*) echo CORRECT ;;\n  *'red kayak'*) echo 'ANSWER: kayak' ;;\n  *) echo 'SEARCH: what boat did Melanie buy' ;;",
        );
        let verdicts = judge(
            &report(dir.path()),
            &command,
            &server.base,
            STEPS,
            SERVER_TIMEOUT,
        )
        .unwrap();
        let judged = &verdicts.questions[0];
        assert_eq!(judged.answer.as_deref(), Some("kayak"), "{judged:?}");
        assert_eq!(judged.correct, Some(true));
        assert_eq!(
            (judged.steps, judged.searches, judged.gets),
            (Some(2), Some(2), Some(0))
        );
        let second = served_json(
            serde_json::from_value::<SearchResponse>(
                serde_json::from_str(&found("index:9", "Melanie bought a red kayak")).unwrap(),
            )
            .unwrap()
            .hits
            .remove(0),
        )
        .unwrap();
        assert_eq!(
            judged.context_tokens,
            chunk::count_tokens(&format!("[{FIRST}]\n\n"))
                + chunk::count_tokens(&format!("[{second}]\n\n"))
        );
        let seen = server.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(seen[0].contains("project=locomo-conv-1"), "{seen:?}");
        assert!(seen[0].contains("source=sessions"), "{seen:?}");
        let all = verdicts
            .scores
            .iter()
            .find(|score| score.category == "all")
            .unwrap();
        assert_eq!((all.steps, all.searches), (Some(2.0), Some(2.0)));
        let shown = table(&verdicts);
        assert!(shown.contains("mode: loop"), "{shown}");
        assert!(shown.contains("steps  searches  wall_ms"), "{shown}");
    }

    #[test]
    fn a_reader_that_never_answers_stops_at_the_step_limit_as_a_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let server = stub(|_| Some(found("index:9", "nothing about boats")));
        let command = agent(dir.path(), "  *) echo 'SEARCH: boat' ;;");
        let verdicts = judge(
            &report(dir.path()),
            &command,
            &server.base,
            3,
            SERVER_TIMEOUT,
        )
        .unwrap();
        let judged = &verdicts.questions[0];
        assert_eq!(judged.answer, None);
        assert!(judged.refused);
        assert_eq!(judged.correct, Some(false));
        // The third call's search never runs, since no step is left to read it
        assert_eq!((judged.steps, judged.searches), (Some(3), Some(3)));
        assert_eq!(
            fs::read_to_string(dir.path().join("calls"))
                .unwrap()
                .lines()
                .count(),
            3,
            "three reader calls and no grade"
        );
        let all = verdicts
            .scores
            .iter()
            .find(|score| score.category == "all")
            .unwrap();
        assert!((all.refused - 1.0).abs() < f64::EPSILON);
        assert!(all.accuracy.abs() < f64::EPSILON);
    }

    #[test]
    fn a_blocked_brain_ends_the_run_with_an_error_and_no_hang() {
        let dir = tempfile::tempdir().unwrap();
        let server = stub(|_| None);
        let command = agent(dir.path(), "  *) echo 'SEARCH: boat' ;;");
        let started = Instant::now();
        let err = judge(
            &report(dir.path()),
            &command,
            &server.base,
            STEPS,
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
        let text = format!("{err:#}");
        assert!(text.contains("the run stopped"), "{text}");
        assert!(text.contains(&server.base), "{text}");
    }

    #[test]
    fn a_reply_names_its_move_on_any_line_and_plain_text_is_the_answer() {
        assert_eq!(
            parse("Let me look.\nGET: h3 turns=2-4"),
            Move::Get {
                hit: "h3".into(),
                lines: None,
                turns: Some("2-4".into())
            }
        );
        assert_eq!(
            parse("**SEARCH:** kayak trip"),
            Move::Search("kayak trip".into())
        );
        assert_eq!(parse("answer: 7 May"), Move::Answer("7 May".into()));
        assert_eq!(parse("7 May 2023"), Move::Answer("7 May 2023".into()));
    }

    #[test]
    fn labels_stand_for_index_ids_and_a_served_hit_drops_its_score() {
        let mut labels = Labels::default();
        assert_eq!(
            labels.relabel(FIRST),
            r#"{"id":"h1","title":"s1","snippet":"we went on a trip"}"#
        );
        assert_eq!(labels.label("index:9"), "h2");
        assert_eq!(labels.label("index:1"), "h1");
        assert_eq!(labels.id("h2"), Some("index:9"));
        assert_eq!(labels.id("h3"), None);
        assert_eq!(labels.id("h0"), None);
    }
}
