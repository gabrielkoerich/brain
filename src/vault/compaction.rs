//! The project's handoff taken from the compaction summary of a Claude session, which the server
//! writes when its watcher or a session append indexes the session. No model runs for it

use std::fs;

use anyhow::{Context, Result};
use rusqlite::OptionalExtension;

use crate::clock::{self, minute_utc, stamp_secs};
use crate::store::db::{Apply, ApplyCx, ApplyOut, Writer, Written};
use crate::store::errors::check_slug;
use crate::store::sqlite::Db;
use crate::text::marks::{
    self, CLAUDE, HEADING, NEWER, cut_note, last_turns, one_line, strip_marks,
};
use crate::vault::write::{
    Handoff, body_of, doc_id, finish, nothing_written, summary_handoff, vault_source,
};

/// The characters of a summary a handoff note keeps, about 1,500 tokens
const SUMMARY_CAP: usize = 6_000;
/// How far past the clock a summary time may be, for a client clock a little ahead
const SUMMARY_SKEW_SECS: u64 = 5 * 60;
const TITLE_CAP: usize = 120;
/// The line Claude starts every summary with
const LEAD_IN: &str = "This session is being continued from a previous conversation";
/// The order Claude ends a summary with, meant for the model that resumes and not for a new session
const SIGN_OFF: &str = "Please continue the conversation from where we left";

/// The session a handoff names in its header
struct Session<'a> {
    title: &'a str,
    id: &'a str,
    agent: &'a str,
}

struct CompactedJob {
    path: String,
}

/// A session's id, title, agent, source, project, name and created
type SessionDoc = (
    i64,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

impl Apply for CompactedJob {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        compacted_on_writer(cx, &self.path)
    }
}

/**
 * The time of the newest compaction summary in a session archive body, in seconds since the epoch,
 * and the handoff body taken from it. None when the body has no summary or its summary has no
 * time, since such a summary cannot be weighed against a handoff. The turns after the summary stay
 * out, since Recent sessions shows them and they would change the note on every turn
 **/
fn handoff_body(session: &Session<'_>, body: &str) -> Option<(u64, String)> {
    let body = strip_marks(body);
    let (stamp, text) = last_turns(&body.text).summary?;
    let at = stamp_secs(stamp?)?;
    let summary = summary_text(text);
    if summary.is_empty() {
        return None;
    }

    let title = one_line(session.title, TITLE_CAP);
    let out = format!(
        "{HEADING}\n\nSession: {} ({}), {}, summary at {} UTC\n\n{}\n\n{NEWER} {} for the whole session\n",
        if title.is_empty() { "untitled" } else { &title },
        session.id,
        session.agent,
        minute_utc(at),
        cut_note(summary, SUMMARY_CAP),
        session.id
    );
    Some((at, out))
}

/// The summary as Claude wrote it, without its lead-in line and its closing order to the model
fn summary_text(text: &str) -> &str {
    let mut text = text.trim();
    if text.starts_with(LEAD_IN) {
        text = text
            .split_once('\n')
            .map_or("", |(_, rest)| rest)
            .trim_start();
    }
    if let Some(at) = text.rfind(SIGN_OFF)
        && (at == 0 || text[..at].ends_with('\n'))
    {
        text = text[..at].trim_end();
    }
    text
}

/**
 * Writes the project's handoff from the session at `doc_path` when its newest summary wins. Only a
 * watcher pass whose parsed file holds a summary calls this, and a tail job does the same on the
 * writer, so `brain ingest`, `brain reindex` and the pass at server start write no handoff, and a
 * turn with no summary costs the writer nothing. A failure is logged, since the session is indexed
 **/
pub fn after_index(writer: &Writer, doc_path: &str) {
    if let Err(err) = compacted_handoff(writer, doc_path.to_string()) {
        eprintln!("handoff from {doc_path}: {err:#}");
    }
}

/// The project's handoff from the newest compaction summary of the session at `path`, a doc path in the session archive
fn compacted_handoff(writer: &Writer, path: String) -> Result<Written> {
    writer.apply(Box::new(CompactedJob { path }))
}

/// The compaction handoff of the session at `path`, run by a job on the writer thread that just indexed it
pub(crate) fn compacted_on_writer(cx: &ApplyCx<'_>, path: &str) -> ApplyOut {
    finish(compacted_in(cx, path))
}

fn compacted_in(cx: &ApplyCx<'_>, path: &str) -> Result<ApplyOut> {
    let config = cx.config.context("writer has no vault")?;
    if vault_source(config).is_err() {
        return Ok(nothing_written());
    }
    let row: Option<SessionDoc> = cx
        .index
        .query_row(
            "SELECT id, title, ifnull(agent, ''), ifnull(source, ''), project, name, created FROM docs
             WHERE path = ?1 AND type = 'session' AND scope = 'project' AND status = 'active'",
            [path],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()?;
    let Some((id, title, agent, source, Some(project), Some(name), created)) = row else {
        return Ok(nothing_written());
    };
    if agent != CLAUDE || source.is_empty() || check_slug(&project, "project").is_err() {
        return Ok(nothing_written());
    }

    let (name_part, rel) = path.split_once('/').context("doc path has no source")?;
    let archive = config
        .source_named(name_part)
        .context("no sessions source")?
        .path
        .join(rel);
    let text =
        fs::read_to_string(&archive).with_context(|| format!("read {}", archive.display()))?;
    let session = Session {
        title: &title,
        id: &doc_id(Db::Index, id),
        agent: &agent,
    };
    let Some((at, body)) = handoff_body(&session, &body_of(&text)) else {
        return Ok(nothing_written());
    };
    // A summary dated in the future, or before its session began, would outrank every later handoff
    let started = created.as_deref().and_then(stamp_secs);
    let now = clock::now_secs();
    if at > now + SUMMARY_SKEW_SECS || started.is_some_and(|started| at < started) {
        return Ok(nothing_written());
    }

    let key = format!("compacted-{name}-{at}");
    // A client clock a little ahead must not outrank a handoff written since
    let at = at.min(now);
    summary_handoff(
        cx,
        &Handoff {
            project,
            body,
            agent: marks::AGENT.into(),
            session: name,
            idempotency_key: key,
        },
        at,
        source,
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::{fs, slice};

    use rusqlite::Connection;

    use super::*;
    use crate::clock::{format_utc, now_secs};
    use crate::config::{self, Config};
    use crate::read::context::{CONTEXT_LINE_CAP, context_text, session_activity};
    use crate::store::acl::Access;
    use crate::store::index::Tail;
    use crate::store::sqlite::open_reader;
    use crate::text::chunk::count_tokens;
    use crate::text::marks::{AGENT, CLAUDE, CODEX};
    use crate::text::redact;
    use crate::upkeep::ingest::{self, Lane, Missing};
    use crate::vault::session::{Push, Session as Archived, Turn, find_in_raw, receive, render};
    use crate::vault::write::{self, Handoff};

    const SESSION: Session<'static> = Session {
        title: "Fix the sync",
        id: "index:7",
        agent: "claude",
    };

    #[test]
    fn a_body_with_no_timed_summary_gives_no_handoff() {
        let plain = "# s\n\n## user\n\nhello\n\n## assistant\n\nhi\n";
        assert_eq!(handoff_body(&SESSION, plain), None);
        let unknown =
            "# s\n\n## summary at unknown\n\nSummary:\n1. Primary Request and Intent: none\n";
        assert_eq!(handoff_body(&SESSION, unknown), None);
    }

    #[test]
    fn the_handoff_drops_the_lead_in_and_the_closing_order_and_leaves_out_later_turns() {
        let body = "# s\n\n## user\n\nbefore\n\n## summary at 2026-11-10T14:20:01.250Z\n\nThis session is being continued from a previous conversation that ran out of context.\n\nSummary:\n1. Primary Request and Intent:\n   Run just sync under bash.\n\nPlease continue the conversation from where we left it off without asking the user any further questions.\n\n## user\n\nnow run the tests\n";
        let (at, text) = handoff_body(&SESSION, body).unwrap();
        assert_eq!(
            text,
            "# Handoff from a compacted session\n\nSession: Fix the sync (index:7), claude, summary at 2026-11-10 14:20 UTC\n\nSummary:\n1. Primary Request and Intent:\n   Run just sync under bash.\n\nTurns after this summary are newer: see Recent sessions, or get index:7 for the whole session\n"
        );
        assert_eq!(Some(at), stamp_secs("2026-11-10T14:20:01Z"));
    }

    #[test]
    fn a_long_summary_is_cut_to_the_cap() {
        let paragraph = "word ".repeat(400);
        let summary = [paragraph.trim(); 4].join("\n\n");
        let body = format!("## summary at 2026-11-10T14:20:00Z\n\n{summary}\n");
        let (_, text) = handoff_body(&SESSION, &body).unwrap();
        assert!(text.len() < SUMMARY_CAP + 300, "{}", text.len());
        assert!(
            text.ends_with("\n\nTurns after this summary are newer: see Recent sessions, or get index:7 for the whole session\n"),
            "{text}"
        );
    }

    const HANDOFF: &str = "vault/projects/webapp/handoff.md";

    struct Tree {
        _dir: tempfile::TempDir,
        config: Config,
        writer: Option<Writer>,
    }

    impl Tree {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (vault, data) = (dir.path().join("vault"), dir.path().join("data"));
            fs::create_dir_all(&vault).unwrap();
            let config = config::parse(&format!(
                "vault = \"{vault}\"\ndata_dir = \"{data}\"\n[[sources]]\nname = \"vault\"\npath = \"{vault}\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n",
                vault = vault.display(),
                data = data.display()
            ))
            .unwrap();
            let writer = Some(Writer::open(&config).unwrap());
            Self {
                _dir: dir,
                config,
                writer,
            }
        }

        fn writer(&self) -> &Writer {
            self.writer.as_ref().unwrap()
        }

        /// A whole push of a session, then the watcher's pass over the file it wrote
        fn push(&self, session: &Archived) -> PathBuf {
            let project = session.project.clone().unwrap_or_default();
            self.receive(session, render(session, &project));
            let file = find_in_raw(&self.config, &session.agent, &session.id).unwrap();
            self.watch(Some(&file));
            file
        }

        fn receive(&self, session: &Archived, text: String) {
            receive(
                &self.config,
                self.writer(),
                Push {
                    agent: session.agent.clone(),
                    id: session.id.clone(),
                    hash: format!("h-{}", text.len()),
                    mtime: 1,
                    ignore: false,
                    text: Some(text),
                    started: session.started.clone(),
                    rules: Vec::new(),
                    append: false,
                    prev_hash: None,
                },
            )
            .unwrap();
        }

        /// One watcher pass over the session archive, of `file` or of all of it
        fn watch(&self, file: Option<&PathBuf>) {
            let lane = Lane {
                sources: vec![config::SESSIONS.to_string()],
                inbox: false,
                present: Vec::new(),
            };
            ingest::ingest_lane(
                &self.config,
                self.writer(),
                &lane,
                file.map(slice::from_ref),
            )
            .unwrap();
        }

        /// An append push of turns as the collector renders them
        fn append(&self, agent: &str, id: &str, turns: &str) {
            let file = find_in_raw(&self.config, agent, id).unwrap();
            let prev = Tail::of(&fs::read(&file).unwrap());
            receive(
                &self.config,
                self.writer(),
                Push {
                    agent: agent.to_string(),
                    id: id.to_string(),
                    hash: format!("a-{}", prev.len),
                    mtime: 2,
                    ignore: false,
                    text: Some(turns.to_string()),
                    started: None,
                    rules: Vec::new(),
                    append: true,
                    prev_hash: Some(prev.to_string()),
                },
            )
            .unwrap();
        }

        fn handoff(&self) -> Option<String> {
            fs::read_to_string(self.handoff_file()).ok()
        }

        fn handoff_file(&self) -> PathBuf {
            self.config.vault.join("projects/webapp/handoff.md")
        }

        /// Changes the index beside the writer, as decay or a prune left it
        fn sql(&self, statements: &str) {
            Connection::open(self.config.index_db())
                .unwrap()
                .execute_batch(statements)
                .unwrap();
        }

        fn status(&self) -> String {
            let conn = open_reader(&self.config.index_db()).unwrap();
            conn.query_row(
                "SELECT status FROM docs WHERE path = ?1",
                [HANDOFF],
                |row| row.get(0),
            )
            .unwrap()
        }

        /// The handoff row's rev, agent and source
        fn row(&self) -> Option<(i64, String, String)> {
            let conn = open_reader(&self.config.index_db()).unwrap();
            conn.query_row(
                "SELECT rev, agent, source FROM docs WHERE path = ?1",
                [HANDOFF],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .ok()
        }

        fn doc_id(&self, file: &PathBuf) -> String {
            self.id_of(&doc_path(&self.config, file))
        }

        fn handoff_id(&self) -> String {
            self.id_of(HANDOFF)
        }

        fn id_of(&self, path: &str) -> String {
            let conn = open_reader(&self.config.index_db()).unwrap();
            let id: i64 = conn
                .query_row("SELECT id FROM docs WHERE path = ?1", [path], |row| {
                    row.get(0)
                })
                .unwrap();
            format!("index:{id}")
        }
    }

    fn doc_path(config: &Config, file: &PathBuf) -> String {
        format!(
            "{}/{}",
            config::SESSIONS,
            config.sessions_source().rel(file)
        )
    }

    fn summary(at: &str, text: &str) -> Turn {
        Turn::Summary {
            at: Some(at.to_string()),
            text: format!(
                "This session is being continued from a previous conversation that ran out of context.\n\nSummary:\n1. Primary Request and Intent: {text}"
            ),
        }
    }

    fn archived(agent: &str, id: &str, turns: Vec<Turn>) -> Archived {
        Archived {
            agent: agent.to_string(),
            id: id.to_string(),
            title: Some(format!("Session {id}")),
            project: Some("webapp".into()),
            started: Some("2026-11-10T09:00:00Z".into()),
            updated: Some("2026-11-10T09:30:00Z".into()),
            turns,
            ..Archived::default()
        }
    }

    fn user(text: &str) -> Turn {
        Turn::User(text.to_string())
    }

    fn reply(text: &str) -> Turn {
        Turn::Assistant(text.to_string())
    }

    #[test]
    fn a_pushed_session_with_a_summary_writes_the_handoff_from_it() {
        let tree = Tree::new();
        assert_eq!(tree.handoff(), None);
        let file = tree.push(&archived(
            CLAUDE,
            "s1",
            vec![
                user("make just sync run under bash"),
                reply("looking at the justfile"),
                summary("2026-11-10T10:00:00Z", "Run just sync under bash."),
                user("now run the tests"),
                reply("All 12 tests pass."),
            ],
        ));

        let text = tree.handoff().unwrap();
        let body = text.split_once("\n---\n").unwrap().1;
        let id = tree.doc_id(&file);
        assert_eq!(
            body,
            format!(
                "\n# Handoff from a compacted session\n\nSession: Session s1 ({id}), claude, summary at 2026-11-10 10:00 UTC\n\nSummary:\n1. Primary Request and Intent: Run just sync under bash.\n\nTurns after this summary are newer: see Recent sessions, or get {id} for the whole session\n"
            )
        );
        // Only `updated` carries the summary time, so decay ages the note from when it was written
        let field = |key: &str| {
            text.lines()
                .find(|line| line.starts_with(key))
                .unwrap_or_else(|| panic!("{text}"))
                .to_string()
        };
        assert!(
            field("updated: ").contains("2026-11-10T10:00:00Z"),
            "{text}"
        );
        assert!(!field("created: ").contains("2026-11-10T10:00"), "{text}");
        let (rev, agent, source) = tree.row().unwrap();
        assert_eq!(
            (rev, agent.as_str(), source.as_str()),
            (1, AGENT, "claude:session/s1")
        );
    }

    /// An agent's handoff, indexed from the vault, written at `updated`
    fn agent_handoff(tree: &Tree, updated: &str, body: &str) {
        let file = tree.handoff_file();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            format!(
                "---\nname: handoff\ntitle: Handoff\ntype: handoff\nscope: project\nproject: webapp\nstatus: active\nsource: codex:session/x\nagent: codex\nupdated: {updated}\n---\n\n{body}\n"
            ),
        )
        .unwrap();
        ingest::ingest(&tree.config, tree.writer()).unwrap();
    }

    #[test]
    fn a_summary_never_replaces_a_handoff_the_owner_gave_to_others() {
        let tree = Tree::new();
        agent_handoff(&tree, "2026-11-10T08:00:00Z", "The owner's plan.");
        let moved = tree
            .handoff()
            .unwrap()
            .replace("scope: project\nproject: webapp\n", "scope: global\n");
        fs::write(tree.handoff_file(), &moved).unwrap();
        tree.push(&archived(
            CLAUDE,
            "s1",
            vec![summary("2026-11-10T11:00:00Z", "A newer state.")],
        ));
        assert_eq!(tree.handoff().unwrap(), moved);
    }

    #[test]
    fn an_agent_handoff_newer_than_the_summary_stays_and_an_older_one_is_replaced() {
        let tree = Tree::new();
        agent_handoff(&tree, "2026-11-10T12:00:00Z", "Goal: the agent wrote this.");
        let agent = tree.handoff().unwrap();
        tree.push(&archived(
            CLAUDE,
            "s1",
            vec![summary("2026-11-10T11:00:00Z", "An older state.")],
        ));
        assert_eq!(tree.handoff().unwrap(), agent);

        tree.push(&archived(
            CLAUDE,
            "s2",
            vec![summary("2026-11-10T13:00:00Z", "A newer state.")],
        ));
        let text = tree.handoff().unwrap();
        assert!(text.contains(HEADING), "{text}");
        assert!(text.contains("A newer state."), "{text}");
        assert_eq!(tree.row().unwrap().2, "claude:session/s2");
    }

    #[test]
    fn an_agent_handoff_from_the_same_minute_as_the_summary_stays() {
        let tree = Tree::new();
        agent_handoff(&tree, "2026-11-10T10:00:30Z", "Goal: the agent wrote this.");
        let agent = tree.handoff().unwrap();
        tree.push(&archived(
            CLAUDE,
            "s1",
            vec![summary("2026-11-10T10:00:45Z", "The same minute.")],
        ));
        assert_eq!(tree.handoff().unwrap(), agent);
    }

    #[test]
    fn indexing_the_same_session_again_keeps_the_handoff_and_its_rev() {
        let mut tree = Tree::new();
        let session = archived(
            CLAUDE,
            "s1",
            vec![
                summary("2026-11-10T10:00:00Z", "Run just sync under bash."),
                user("now run the tests"),
            ],
        );
        let file = tree.push(&session);
        let (first, rev) = (tree.handoff().unwrap(), tree.row().unwrap().0);

        tree.receive(&session, render(&session, "webapp"));
        tree.watch(Some(&file));
        let doc = doc_path(&tree.config, &file);
        after_index(tree.writer(), &doc);
        assert_eq!(tree.handoff().unwrap(), first);
        assert_eq!(tree.row().unwrap().0, rev);

        // A reindex forgets the idempotency key, so the summary time decides
        drop(tree.writer.take());
        ingest::reindex(&tree.config, Missing::Refuse).unwrap();
        tree.writer = Some(Writer::open(&tree.config).unwrap());
        let reindexed = tree.row().unwrap().0;
        after_index(tree.writer(), &doc);
        assert_eq!(tree.handoff().unwrap(), first);
        assert_eq!(tree.row().unwrap().0, reindexed);
    }

    #[test]
    fn a_rewatched_session_with_more_turns_and_the_same_summary_rewrites_nothing() {
        let tree = Tree::new();
        let mut session = archived(
            CLAUDE,
            "s1",
            vec![summary("2026-11-10T10:00:00Z", "Run just sync under bash.")],
        );
        tree.push(&session);
        let (first, rev) = (tree.handoff().unwrap(), tree.row().unwrap().0);

        session.turns.push(user("now run the tests"));
        session.turns.push(reply("All 12 tests pass."));
        tree.push(&session);
        tree.watch(None);
        assert_eq!(tree.handoff().unwrap(), first);
        assert_eq!(tree.row().unwrap().0, rev);
    }

    #[test]
    fn only_an_append_with_a_newer_summary_replaces_the_handoff() {
        let tree = Tree::new();
        tree.push(&archived(
            CLAUDE,
            "s1",
            vec![summary("2026-11-10T10:00:00Z", "Run just sync under bash.")],
        ));
        let (first, rev) = (tree.handoff().unwrap(), tree.row().unwrap().0);
        tree.append(
            CLAUDE,
            "s1",
            "\n## user\n\nnow run the tests\n\n## assistant\n\nAll 12 tests pass.\n",
        );
        assert_eq!(tree.handoff().unwrap(), first);
        assert_eq!(tree.row().unwrap().0, rev);

        let secret = redact::github_token();
        tree.append(
            CLAUDE,
            "s1",
            &format!(
                "\n## summary at 2026-11-10T11:00:00Z\n\nSummary:\n1. Primary Request and Intent: Open the PR with {secret}.\n"
            ),
        );
        let text = tree.handoff().unwrap();
        assert!(text.contains("summary at 2026-11-10 11:00 UTC"), "{text}");
        assert!(text.contains("Open the PR with "), "{text}");
        assert!(!text.contains(&secret), "{text}");
        assert_eq!(tree.row().unwrap().0, rev + 1);
    }

    #[test]
    fn a_hand_edit_of_a_summary_handoff_outranks_an_older_summary() {
        let tree = Tree::new();
        tree.push(&archived(
            CLAUDE,
            "s1",
            vec![summary("2026-11-10T10:00:00Z", "Run just sync under bash.")],
        ));
        let edited = format!(
            "{}The owner added this.\n",
            tree.handoff().unwrap().replace("T10:00:00Z", "T12:00:00Z")
        );
        assert!(edited.contains(HEADING), "{edited}");
        fs::write(tree.handoff_file(), &edited).unwrap();
        ingest::ingest(&tree.config, tree.writer()).unwrap();

        tree.append(
            CLAUDE,
            "s1",
            "\n## summary at 2026-11-10T11:00:00Z\n\nSummary:\n1. Primary Request and Intent: A later state.\n",
        );
        assert_eq!(tree.handoff().unwrap(), edited);
    }

    #[test]
    fn a_summary_weighs_and_keeps_a_hand_edit_the_index_has_not_seen() {
        let tree = Tree::new();
        tree.push(&archived(
            CLAUDE,
            "s1",
            vec![summary("2026-11-10T10:00:00Z", "Run just sync under bash.")],
        ));
        let newer = "\n## summary at 2026-11-10T11:00:00Z\n\nSummary:\n1. Primary Request and Intent: A later state.\n";
        let edited = format!("{}The owner added this.\n", tree.handoff().unwrap());
        let moved = edited.replace("T10:00:00Z", "T12:00:00Z");
        fs::write(tree.handoff_file(), &moved).unwrap();
        tree.append(CLAUDE, "s1", newer);
        assert_eq!(tree.handoff().unwrap(), moved);

        // An edit that left `updated` alone loses to the summary, and the inbox keeps its text
        fs::write(tree.handoff_file(), &edited).unwrap();
        tree.append(CLAUDE, "s1", &newer.replace("T11:", "T13:"));
        let text = tree.handoff().unwrap();
        assert!(text.contains("A later state."), "{text}");
        let copies: Vec<String> = fs::read_dir(tree.config.vault.join("inbox"))
            .unwrap()
            .map(|file| fs::read_to_string(file.unwrap().path()).unwrap())
            .collect();
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert!(copies[0].contains("The owner added this."), "{copies:?}");
    }

    #[test]
    fn a_summary_from_the_future_or_from_before_its_session_writes_nothing() {
        let tree = Tree::new();
        tree.push(&archived(
            CLAUDE,
            "s1",
            vec![summary("2099-01-01T00:00:00Z", "A future state.")],
        ));
        tree.push(&archived(
            CLAUDE,
            "s2",
            vec![summary("2026-11-10T08:00:00Z", "Before the session began.")],
        ));
        assert_eq!(tree.handoff(), None);
    }

    #[test]
    fn a_stale_handoff_is_replaced_by_a_newer_summary() {
        let tree = Tree::new();
        tree.push(&archived(
            CLAUDE,
            "s1",
            vec![summary("2026-11-10T10:00:00Z", "The first state.")],
        ));
        tree.sql(&format!(
            "UPDATE docs SET status = 'stale' WHERE path = '{HANDOFF}'"
        ));
        tree.push(&archived(
            CLAUDE,
            "s2",
            vec![summary("2026-11-10T11:00:00Z", "The second state.")],
        ));
        let text = tree.handoff().unwrap();
        assert!(text.contains("The second state."), "{text}");
        assert_eq!(tree.status(), "active");
    }

    #[test]
    fn a_pruned_handoff_comes_back_only_from_a_summary_newer_than_the_prune() {
        let tree = Tree::new();
        tree.push(&archived(
            CLAUDE,
            "s1",
            vec![summary("2026-11-10T10:00:00Z", "The first state.")],
        ));
        tree.sql(&format!(
            "DELETE FROM docs WHERE path = '{HANDOFF}';
             INSERT INTO ledger (ts, kind, path, payload) VALUES (datetime('now', '-1 hour'), 'prune', '{HANDOFF}', '{{}}');"
        ));
        fs::remove_file(tree.handoff_file()).unwrap();

        tree.push(&archived(
            CLAUDE,
            "s2",
            vec![summary(
                "2026-11-10T10:30:00Z",
                "An old state pushed again.",
            )],
        ));
        assert_eq!(tree.handoff(), None);

        let recent = format_utc(now_secs() - 600);
        tree.push(&archived(
            CLAUDE,
            "s3",
            vec![summary(&recent, "A state after the prune.")],
        ));
        let text = tree.handoff().unwrap();
        assert!(text.contains("A state after the prune."), "{text}");
    }

    #[test]
    fn a_summary_from_a_clock_ahead_is_dated_now_and_keeps_a_handoff_written_since() {
        let tree = Tree::new();
        let now = now_secs();
        agent_handoff(&tree, &format_utc(now + 120), "Goal: the agent wrote this.");
        let agent = tree.handoff().unwrap();
        tree.push(&archived(
            CLAUDE,
            "s1",
            vec![summary(
                &format_utc(now + 240),
                "A state from a fast clock.",
            )],
        ));
        assert_eq!(tree.handoff().unwrap(), agent);
    }

    #[test]
    fn a_summary_handoff_does_not_count_as_the_session_writing_one() {
        let tree = Tree::new();
        tree.push(&archived(
            CLAUDE,
            "s1",
            vec![summary("2026-11-10T10:00:00Z", "Run just sync under bash.")],
        ));
        assert!(tree.handoff().is_some());
        let activity = session_activity(&tree.config, "webapp", "s1", &Access::all()).unwrap();
        assert!(!activity.handoff, "{activity:?}");
    }

    #[test]
    fn a_late_distill_keeps_a_newer_summary_handoff() {
        let tree = Tree::new();
        tree.push(&archived(
            CLAUDE,
            "s1",
            vec![summary("2026-11-10T10:00:00Z", "Run just sync under bash.")],
        ));
        let first = tree.handoff().unwrap();
        let written = write::distilled_handoff(
            tree.writer(),
            &Access::all(),
            Handoff {
                project: "webapp".into(),
                body: "Goal: an older session's state.\n".into(),
                agent: "brain".into(),
                session: "d1".into(),
                idempotency_key: "distill-d1".into(),
            },
            Some("2026-11-10T09:00:00Z".into()),
        )
        .unwrap();
        assert_eq!(written.status, "kept");
        assert_eq!(tree.handoff().unwrap(), first);
    }

    #[test]
    fn of_two_sessions_in_one_project_the_newer_summary_wins() {
        let tree = Tree::new();
        tree.push(&archived(
            CLAUDE,
            "s1",
            vec![summary("2026-11-10T10:00:00Z", "The first state.")],
        ));
        tree.push(&archived(
            CLAUDE,
            "s2",
            vec![summary("2026-11-10T11:00:00Z", "The second state.")],
        ));
        let newer = tree.handoff().unwrap();
        assert!(newer.contains("The second state."), "{newer}");

        tree.push(&archived(
            CLAUDE,
            "s1",
            vec![
                summary("2026-11-10T10:00:00Z", "The first state."),
                user("a later turn of the first"),
                reply("done"),
            ],
        ));
        assert_eq!(tree.handoff().unwrap(), newer);
    }

    #[test]
    fn brain_reindex_and_ingest_write_no_handoff() {
        let mut tree = Tree::new();
        let session = archived(
            CLAUDE,
            "s1",
            vec![summary("2026-11-10T10:00:00Z", "Run just sync under bash.")],
        );
        tree.receive(&session, render(&session, "webapp"));
        ingest::ingest(&tree.config, tree.writer()).unwrap();
        assert_eq!(tree.handoff(), None);

        drop(tree.writer.take());
        ingest::reindex(&tree.config, Missing::Refuse).unwrap();
        assert_eq!(tree.handoff(), None);
    }

    #[test]
    fn a_session_with_no_summary_no_project_or_another_agent_writes_nothing() {
        let tree = Tree::new();
        tree.push(&archived(CLAUDE, "plain", vec![user("hello"), reply("hi")]));
        tree.push(&archived(
            CODEX,
            "c1",
            vec![summary("2026-11-10T10:00:00Z", "A codex state.")],
        ));

        // The collector never stores a session with no project, so this archive is written by hand
        let file = tree.config.raw_dir().join("claude/2026-11/loose.md");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            "---\nname: loose\ntitle: Loose\ntype: session\nscope: project\nstatus: active\nsource: claude:session/loose\nagent: claude\n---\n# Loose\n\n## summary at 2026-11-10T10:00:00Z\n\nSummary:\n1. Primary Request and Intent: none\n",
        )
        .unwrap();
        tree.watch(Some(&file));
        assert_eq!(tree.handoff(), None);
        assert_eq!(tree.row(), None);
    }

    /// Two plain sessions beside the one that wrote the handoff
    fn two_more_sessions(tree: &Tree) {
        for id in ["s2", "s3"] {
            tree.push(&archived(
                CLAUDE,
                id,
                vec![
                    user(&format!("what does {id} do")),
                    reply(&format!("{id} fixes the sync")),
                ],
            ));
        }
    }

    /// The session start text, its Handoff section and its Recent sessions section
    fn session_start(tree: &Tree) -> (String, String, String) {
        let text = context_text(&tree.config, Some("webapp"), None, None, &Access::all()).unwrap();
        let handoff = text.find("# Handoff\n").unwrap_or_else(|| panic!("{text}"));
        let recent = text
            .find("# Recent sessions\n")
            .unwrap_or_else(|| panic!("{text}"));
        (
            text.clone(),
            text[handoff..recent].to_string(),
            text[recent..].to_string(),
        )
    }

    fn entries(recent: &str) -> usize {
        recent
            .lines()
            .filter(|line| line.starts_with("- 2026-"))
            .count()
    }

    #[test]
    fn a_summary_handoff_is_cut_at_session_start_and_recent_sessions_stays_whole() {
        let tree = Tree::new();
        let sections: Vec<String> = (1..=12)
            .map(|n| {
                let bullets: Vec<String> = (1..=6)
                    .map(|b| format!("   - The writer applies change {n}.{b} to the index, the vector store and the cache it keeps."))
                    .collect();
                format!("{n}. Section {n}:\n{}", bullets.join("\n"))
            })
            .collect();
        let file = tree.push(&archived(
            CLAUDE,
            "s1",
            vec![
                summary("2026-11-10T10:00:00Z", &sections.join("\n\n")),
                user("now run the tests"),
                reply("All 12 tests pass."),
            ],
        ));
        two_more_sessions(&tree);
        let note = tree.handoff().unwrap();
        assert!(note.len() > 6_000, "{}", note.len());

        let (text, handoff, recent) = session_start(&tree);
        let id = tree.doc_id(&file);
        assert!(
            handoff.contains(&format!(
                "\n{HEADING}\n\nSession: Session s1 ({id}), claude, summary at 2026-11-10 10:00 UTC\n\n"
            )),
            "{handoff}"
        );
        assert!(
            handoff.contains(&format!(
                "\n\nThis note is cut. Call `get {}` for the whole note.\n\n",
                tree.handoff_id()
            )),
            "{handoff}"
        );
        assert!(
            handoff.ends_with(&format!("\n\n{NEWER} {id} for the whole session\n\n")),
            "{handoff}"
        );
        assert!(
            handoff.chars().count() < 2_600,
            "{}",
            handoff.chars().count()
        );
        assert_eq!(entries(&recent), 3, "{recent}");
        assert!(recent.contains("  You: now run the tests"), "{recent}");
        // 741 cl100k tokens when this was written
        let tokens = count_tokens(&text);
        assert!(tokens < 900, "{tokens} session start tokens");
    }

    #[test]
    fn a_long_agent_handoff_stays_whole_and_never_pushes_out_recent_sessions() {
        let tree = Tree::new();
        let lines: Vec<String> = (1..=300).map(|n| format!("- step {n} is done")).collect();
        agent_handoff(&tree, "2026-11-10T12:00:00Z", &lines.join("\n"));
        tree.push(&archived(CLAUDE, "s1", vec![user("hello"), reply("hi")]));
        two_more_sessions(&tree);

        let (text, handoff, recent) = session_start(&tree);
        assert!(handoff.contains("- step 150 is done"), "{handoff}");
        assert!(!handoff.contains("This note is cut."), "{handoff}");
        assert_eq!(entries(&recent), 3, "{recent}");
        assert!(text.lines().count() <= CONTEXT_LINE_CAP, "{text}");
    }
}
