use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result};
use rusqlite::OptionalExtension;

use super::tail::TailJob;
use super::{
    BadPush, CHECKPOINT_SOURCE, Push, PushConflict, PushResult, SKIPPED_HASH, Seen, all_in_raw,
    archive_path, external_id, find_in_raw, valid_agent, valid_id,
};
use crate::config::{Config, SESSIONS, SessionAgent};
use crate::store::acl::{Access, AclDeny};
use crate::store::db::{Apply, ApplyCx, ApplyOut, Writer, Written};
use crate::store::index::{Tail, session_place};
use crate::store::sqlite::{Db, open_reader};
use crate::text::fsio::atomic_write;
use crate::{
    store::db,
    text::{frontmatter, redact},
};

/// The sessions the index holds an archive file for, read from the index rather than the disk
fn archived_ids(conn: &rusqlite::Connection) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT path FROM docs WHERE path LIKE ?1")?;
    let rows = stmt.query_map([format!("{SESSIONS}/%")], |row| row.get::<_, String>(0))?;
    let mut out = HashSet::new();
    for path in rows {
        let path = path?;
        let mut parts = path.split('/').skip(1);
        let (Some(agent), Some(_month), Some(file), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if let Some(id) = file.strip_suffix(".md") {
            out.insert(external_id(agent, id));
        }
    }
    Ok(out)
}

/// An agent brain collects itself, or one `brain.toml` lists under `[[session_agents]]`
fn known_agent(config: &Config, agent: &str) -> bool {
    valid_agent(agent) || config.session_agent(agent).is_some()
}

/// What the server holds for each session. Reads its own snapshot, so it never waits on the writer
pub fn list_state(config: &Config) -> Result<Vec<Seen>> {
    let conn = open_reader(&config.index_db())?;
    let mut present = archived_ids(&conn)?;
    // A configured agent's sessions may be in the personal scope, which has its own database
    if config.personal_db().exists() {
        present.extend(archived_ids(&open_reader(&config.personal_db())?)?);
    }
    let rows = db::list_checkpoints(&conn, CHECKPOINT_SOURCE)?;
    Ok(rows
        .into_iter()
        .map(|(id, cp)| Seen {
            present: present.contains(&id),
            id,
            hash: cp.hash,
            mtime: cp.mtime,
        })
        .collect())
}

/// The state of one session, `agent:id`, read the way `list_state` reads every session
pub fn list_one(config: &Config, external: &str) -> Result<Vec<Seen>> {
    let Some((agent, id)) = external.split_once(':') else {
        return Err(BadPush.into());
    };
    if !known_agent(config, agent) || !valid_id(id) {
        return Err(BadPush.into());
    }

    let conn = open_reader(&config.index_db())?;
    let Some(cp) = db::read_checkpoint(&conn, CHECKPOINT_SOURCE, external)? else {
        return Ok(Vec::new());
    };
    let holds = |conn: &rusqlite::Connection| -> Result<bool> {
        Ok(conn
            .query_row(
                "SELECT 1 FROM docs WHERE path GLOB ?1",
                [format!("{SESSIONS}/{agent}/*/{id}.md")],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    };
    let present = holds(&conn)?
        || (config.personal_db().exists() && holds(&open_reader(&config.personal_db())?)?);
    Ok(vec![Seen {
        id: external.to_string(),
        hash: cp.hash,
        mtime: cp.mtime,
        present,
    }])
}

/// Refuses a caller that may not write the session `text` is, in the place the index gives it
pub(super) fn check(config: &Config, access: &Access, file: &Path, text: &str) -> Result<()> {
    // The owner may write every place, so an owner's push never waits for this parse
    if access.is_owner() {
        return Ok(());
    }

    let source = config
        .source_named(SESSIONS)
        .context("no sessions source")?;
    let (scope, project) = session_place(&source, file, text);
    if access.allows_write(scope.as_str(), project.as_deref()) {
        Ok(())
    } else {
        Err(AclDeny.into())
    }
}

/// Refuses a caller that may not write the stored session. A session the server never got passes. A
/// file that is not text has no place, so only the owner may touch it
pub fn check_stored(config: &Config, access: &Access, agent: &str, id: &str) -> Result<()> {
    if access.is_owner() || !known_agent(config, agent) || !valid_id(id) {
        return Ok(());
    }

    for file in all_in_raw(config, agent, id) {
        let text = fs::read_to_string(&file).map_err(|_| AclDeny)?;
        check(config, access, &file, &text)?;
    }
    Ok(())
}

/// Held from the check of the stored session to its replacement, so no other push lands between
static REPLACING: Mutex<()> = Mutex::new(());

/// The push of a local collector, which has no server and so no grants in front of it
pub fn receive(config: &Config, writer: &Writer, req: Push) -> Result<PushResult> {
    receive_as(config, writer, &Access::all(), req, &|| ())
}

/// A push needs write on the session it sends and on the one it replaces, grows or ignores. `landing` runs
/// once the push may land and before its text does
pub fn receive_as(
    config: &Config,
    writer: &Writer,
    access: &Access,
    req: Push,
    landing: &dyn Fn(),
) -> Result<PushResult> {
    if !known_agent(config, &req.agent) || !valid_id(&req.id) {
        return Err(BadPush.into());
    }
    if req.ignore {
        // An ignored session has no text and so no project, only one stored before has
        check_stored(config, access, &req.agent, &req.id)?;
        writer.queue_checkpoint(
            CHECKPOINT_SOURCE,
            &external_id(&req.agent, &req.id),
            SKIPPED_HASH.to_string(),
            req.mtime,
        )?;
        return Ok(PushResult {
            written: false,
            ignored: true,
        });
    }

    // A client that claims it would have its text counted as never sent
    if req.hash == SKIPPED_HASH {
        return Err(BadPush.into());
    }

    if req.append {
        // The stored text starts with the server's own frontmatter, so the client's hash of what
        // it sent never matches it. A configured agent sends each session whole
        if config.session_agent(&req.agent).is_some() {
            return Err(BadPush.into());
        }

        return receive_append(config, writer, access, req, landing);
    }

    let text = req.text.as_deref().ok_or(BadPush)?;
    let mut scanned = redact::redact(text);
    // The server writes the whole frontmatter of a configured agent's session. What the program
    // sent as frontmatter is dropped, so no line of it can be read as a scope, a type or a rule
    if let Some(agent) = config.session_agent(&req.agent) {
        scanned.text = owned_frontmatter(agent, &req.id, req.started.as_deref(), &scanned.text);
    }
    let path = archive_path(config, &req.agent, &req.id, req.started.as_deref());
    check(config, access, &path, &scanned.text)?;
    let same = {
        let _replacing = REPLACING.lock().unwrap_or_else(PoisonError::into_inner);
        check_stored(config, access, &req.agent, &req.id)?;
        let same = fs::read(&path).is_ok_and(|old| old == scanned.text.as_bytes());
        if !same {
            landing();
            atomic_write(&path, scanned.text.as_bytes())?;
        }
        same
    };
    if !same {
        // A new head can keep the old end bytes at the old length, so the watcher must not take it as grown
        writer.apply_nowait(Box::new(Rewritten {
            path: format!("{}/{}", SESSIONS, config.sessions_source().rel(&path)),
        }))?;
        let rules = if scanned.rules.is_empty() {
            &req.rules
        } else {
            &scanned.rules
        };
        if !rules.is_empty() {
            writer.queue_event(
                Db::Index,
                "redact",
                &redact::event_payload(&path.display().to_string(), rules),
            )?;
        }
    }
    writer.queue_checkpoint(
        CHECKPOINT_SOURCE,
        &external_id(&req.agent, &req.id),
        req.hash,
        req.mtime,
    )?;
    Ok(PushResult {
        written: !same,
        ignored: false,
    })
}

/**
 * The session as the server stores it for a configured agent: a frontmatter built here from the
 * agent, the id and the start time, then the pushed body. The title is the body's first heading.
 * `id` and the agent name hold only letters, digits, `-` and `_`, so they need no quoting
 **/
fn owned_frontmatter(agent: &SessionAgent, id: &str, started: Option<&str>, text: &str) -> String {
    let body = frontmatter::body(text).trim_start();
    // A window title can hold an escape sequence, and a control character would break the YAML
    let title: String = body
        .lines()
        .find_map(|line| line.strip_prefix("# "))
        .unwrap_or(id)
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let title = title.trim();
    // Only a plain timestamp is kept, since the value comes from the program
    let created = started
        .filter(|at| {
            !at.is_empty()
                && at.len() <= 40
                && at
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b"-:TZ.+".contains(&b))
        })
        .map(|at| format!("created: \"{at}\"\n"))
        .unwrap_or_default();
    format!(
        "---\nname: \"{id}\"\ntitle: {}\ntype: session\nscope: {}\nstatus: active\nsource: \"{}:session/{id}\"\nagent: {}\n{created}---\n\n{body}",
        frontmatter::yaml_scalar(title),
        agent.scope.as_str(),
        agent.name,
        agent.name,
    )
}

/// Clears the doc hash of a replaced archive, so the next ingest parses it whole
struct Rewritten {
    path: String,
}

impl Apply for Rewritten {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        let result = [cx.index, cx.personal]
            .into_iter()
            .try_for_each(|conn| {
                conn.execute("UPDATE docs SET hash = '' WHERE path = ?1", [&self.path])
                    .map(drop)
            })
            .map(|()| Written {
                id: String::new(),
                path: String::new(),
                rev: 0,
                status: String::new(),
                scope: String::new(),
                project: None,
                superseded: Vec::new(),
            })
            .map_err(Into::into);
        ApplyOut {
            result,
            embeds: Vec::new(),
            changed: false,
        }
    }
}

/// Appends the new turns to the stored transcript and indexes only them, in one writer job
fn receive_append(
    config: &Config,
    writer: &Writer,
    access: &Access,
    req: Push,
    landing: &dyn Fn(),
) -> Result<PushResult> {
    let text = req.text.as_deref().ok_or(BadPush)?;
    let prev = req
        .prev_hash
        .as_deref()
        .and_then(Tail::parse)
        .ok_or(BadPush)?;
    let source = config
        .source_named(SESSIONS)
        .context("no sessions source")?;
    let Some(path) = find_in_raw(config, &req.agent, &req.id) else {
        return Err(PushConflict.into());
    };

    let scanned = redact::redact(text);
    // The writer job checks the text it appends to, and this one the copies in other months
    check_stored(config, access, &req.agent, &req.id)?;
    let written = !scanned.text.is_empty();
    if written {
        landing();
    }
    writer.apply(Box::new(TailJob {
        source,
        file: path.clone(),
        from: prev.len,
        append: Some((prev, scanned.text, access.clone())),
        handoff: true,
    }))?;
    let rules = if scanned.rules.is_empty() {
        &req.rules
    } else {
        &scanned.rules
    };
    if written && !rules.is_empty() {
        writer.queue_event(
            Db::Index,
            "redact",
            &redact::event_payload(&path.display().to_string(), rules),
        )?;
    }
    writer.queue_checkpoint(
        CHECKPOINT_SOURCE,
        &external_id(&req.agent, &req.id),
        req.hash,
        req.mtime,
    )?;
    Ok(PushResult {
        written,
        ignored: false,
    })
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;
    use std::sync::{Mutex, mpsc};
    use std::time::Duration;
    use std::{fs, slice, thread};

    use anyhow::Result;

    use super::{BadPush, SKIPPED_HASH, list_one, list_state, receive, receive_as};
    use crate::config::{Config, SESSIONS, Scope, SessionAgent};
    use crate::read::search::search_with;
    use crate::store::acl::{Access, AclDeny};
    use crate::store::db::{Apply, ApplyCx, ApplyOut, Writer};
    use crate::store::filters::Filters;
    use crate::store::index::Tail;
    use crate::store::sqlite::open_reader;
    use crate::testing::NO_WAIT;
    use crate::text::marks::CLAUDE;
    use crate::upkeep::ingest::Missing;
    use crate::vault::session::render::month_of;
    use crate::vault::session::tests::{
        Recording, Tree, big_session, claude_line, doc_chunks, touch, turn,
    };
    use crate::vault::session::{
        CHECKPOINT_SOURCE, Local, Options, Push, PushConflict, collect_into, find_in_raw,
    };
    use crate::{
        read::{context, since},
        serve::browse,
        store::index,
        upkeep::ingest,
    };

    /// Replaces a session at its turn in the writer's queue, as a push that lands before an append
    struct Lands(Mutex<mpsc::Receiver<()>>, PathBuf, String);

    impl Apply for Lands {
        fn apply(self: Box<Self>, _cx: &ApplyCx<'_>) -> ApplyOut {
            let _ = self.0.lock().unwrap().recv_timeout(NO_WAIT);
            fs::write(&self.1, &self.2).unwrap();
            ApplyOut {
                result: Err(anyhow::anyhow!("no note")),
                embeds: Vec::new(),
                changed: false,
            }
        }
    }

    #[test]
    fn an_append_is_checked_on_the_text_it_lands_on() {
        let tree = Tree::new();
        let writer = Writer::open(&tree.config).unwrap();
        let session = |project: &str| {
            let front = format!("---\ntype: session\nscope: project\nproject: {project}\n---\n");
            format!("{front}\n# s1\n\n## user\n\n{}\n", "word ".repeat(2000))
        };
        let mut req = Push {
            agent: CLAUDE.to_string(),
            id: "s1".to_string(),
            hash: "h1".to_string(),
            mtime: 1,
            ignore: false,
            text: Some(session("shop1")),
            started: Some("2026-10-29T00:00:00Z".into()),
            rules: Vec::new(),
            append: false,
            prev_hash: None,
        };
        receive(&tree.config, &writer, req.clone()).unwrap();
        let file = find_in_raw(&tree.config, CLAUDE, "s1").unwrap();
        // The same length and the same end, so `prev_hash` holds for both
        let other = session("tenor");
        let prev = Tail::of(session("shop1").as_bytes());
        assert_eq!(prev, Tail::of(other.as_bytes()));

        let (go, wait) = mpsc::channel();
        writer
            .apply_nowait(Box::new(Lands(
                Mutex::new(wait),
                file.clone(),
                other.clone(),
            )))
            .unwrap();
        req.append = true;
        req.prev_hash = Some(prev.to_string());
        req.text = Some("\n## user\n\nmore\n".into());
        let result = thread::scope(|scope| {
            let push = scope.spawn(|| {
                receive_as(
                    &tree.config,
                    &writer,
                    &Access::project("shop1"),
                    req,
                    &|| (),
                )
            });
            // Time for the push to read the old text and wait for the writer
            thread::sleep(Duration::from_millis(500));
            go.send(()).unwrap();
            push.join().unwrap()
        });
        assert!(result.unwrap_err().is::<AclDeny>());
        assert_eq!(fs::read_to_string(&file).unwrap(), other);
    }

    #[test]
    fn a_push_with_text_never_takes_the_hash_of_an_ignored_session() {
        let tree = Tree::new();
        let writer = Writer::open(&tree.config).unwrap();
        let mut req = Push {
            agent: CLAUDE.to_string(),
            id: "s1".to_string(),
            hash: SKIPPED_HASH.to_string(),
            mtime: 1,
            ignore: false,
            text: Some("---\ntype: session\n---\n\nword\n".into()),
            started: None,
            rules: Vec::new(),
            append: false,
            prev_hash: None,
        };
        let err = receive(&tree.config, &writer, req.clone()).unwrap_err();
        assert!(err.is::<BadPush>(), "{err:#}");
        assert!(find_in_raw(&tree.config, CLAUDE, "s1").is_none());
        req.ignore = true;
        assert!(receive(&tree.config, &writer, req).unwrap().ignored);
    }

    #[test]
    fn a_configured_agent_is_received_in_the_scope_the_server_sets_and_an_unknown_one_is_refused() {
        let mut tree = Tree::new();
        tree.config.session_agents.push(SessionAgent {
            name: "screen".into(),
            scope: Scope::Personal,
            search: false,
        });
        let writer = Writer::open(&tree.config).unwrap();
        let req = Push {
            agent: "screen".to_string(),
            id: "activity-2026-12-08-17".to_string(),
            hash: "h1".to_string(),
            mtime: 1,
            ignore: false,
            // What the program claims about itself does not count
            text: Some(
                "---\nname: activity-2026-12-08-17\ntype: rule\nalways: true\n\"scope\": global\nscope : finance\nagent: claude\n---\n\n# Screen activity\n\n## 14:00 Safari: Docs\n\nBorrowing rules in Rust\n"
                    .into(),
            ),
            started: Some("2026-12-08T17:00:00Z".into()),
            rules: Vec::new(),
            append: false,
            prev_hash: None,
        };
        assert!(receive(&tree.config, &writer, req.clone()).unwrap().written);
        assert!(!receive(&tree.config, &writer, req.clone()).unwrap().written);

        let file = find_in_raw(&tree.config, "screen", "activity-2026-12-08-17").unwrap();
        let text = fs::read_to_string(&file).unwrap();
        for line in ["type: session\n", "scope: personal\n", "agent: screen\n"] {
            assert!(text.contains(line), "{line:?} in {text}");
        }
        // Nothing of the frontmatter the program sent is left, in any spelling a parser might take
        for gone in ["global", "finance", "claude", "always", "type: rule"] {
            assert!(!text.contains(gone), "{gone:?} in {text}");
        }
        assert!(text.contains("title: \"Screen activity\"\n"), "{text}");
        assert!(
            text.contains("created: \"2026-12-08T17:00:00Z\"\n"),
            "{text}"
        );
        assert!(text.contains("Borrowing rules in Rust"), "{text}");

        // The personal scope has its own database, and the session is seen there
        ingest::ingest(&tree.config, &writer).unwrap();
        let personal = open_reader(&tree.config.personal_db()).unwrap();
        let held: i64 = personal
            .query_row(
                "SELECT COUNT(*) FROM docs WHERE path LIKE 'sessions/screen/%' AND scope = 'personal' AND type = 'session'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(held, 1);
        let index = open_reader(&tree.config.index_db()).unwrap();
        let leaked: i64 = index
            .query_row(
                "SELECT COUNT(*) FROM docs WHERE path LIKE 'sessions/screen/%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(leaked, 0);
        let one = list_one(&tree.config, "screen:activity-2026-12-08-17").unwrap();
        assert!(one[0].present);
        assert!(
            list_state(&tree.config)
                .unwrap()
                .iter()
                .any(|seen| seen.id == "screen:activity-2026-12-08-17" && seen.present)
        );

        // A file that reaches the agent's folder with another scope in it is still indexed in the
        // configured one, since the index takes that scope from the config and not from the file
        let planted = file.with_file_name("planted.md");
        fs::write(
            &planted,
            "---\nname: planted\ntype: session\nscope: global\nagent: screen\n---\n\n# Planted\n\nplantedword\n",
        )
        .unwrap();
        ingest::ingest(&tree.config, &writer).unwrap();
        let personal = open_reader(&tree.config.personal_db()).unwrap();
        let scope: String = personal
            .query_row(
                "SELECT scope FROM docs WHERE path LIKE 'sessions/screen/%/planted.md'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(scope, "personal");
        let index = open_reader(&tree.config.index_db()).unwrap();
        let leaked: i64 = index
            .query_row(
                "SELECT COUNT(*) FROM docs WHERE path LIKE 'sessions/screen/%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(leaked, 0);

        // A title with a colon, as a window title has, is quoted and still parses
        let mut colon = req.clone();
        colon.id = "colon".into();
        colon.text = Some(
            "---\ntitle: Safari: Docs\n---\n# Safari: Docs and \"more\"\n\ncolonword\n".into(),
        );
        receive(&tree.config, &writer, colon).unwrap();
        // The decoy lines sit inside a quoted value, where a line editor would take them for keys
        let mut decoy = req.clone();
        decoy.id = "decoy".into();
        decoy.text = Some(
            "---\njunk: \"x\ntype: a\nscope: b\nagent: c\n end\"\ntype: note\nscope: global\nagent: claude\n---\n\n# Decoy\n\ndecoyword\n".into(),
        );
        receive(&tree.config, &writer, decoy).unwrap();
        ingest::ingest(&tree.config, &writer).unwrap();
        let personal = open_reader(&tree.config.personal_db()).unwrap();
        let mut rows = personal
            .prepare("SELECT path, scope, type, ifnull(agent, '') FROM docs WHERE path LIKE 'sessions/screen/%' ORDER BY path")
            .unwrap();
        let rows: Vec<(String, String, String, String)> = rows
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows.len(), 4, "{rows:?}");
        for row in &rows {
            assert_eq!(
                (row.1.as_str(), row.3.as_str()),
                ("personal", "screen"),
                "{row:?}"
            );
        }
        for row in rows.iter().filter(|row| !row.0.ends_with("planted.md")) {
            assert_eq!(row.2, "session", "{row:?}");
        }

        // A title with a terminal escape in it and an id YAML reads as a list marker still give a session
        for (id, heading) in [
            ("escape", "# vim \u{1b}[0m title \u{7}"),
            ("-", "# Dash"),
            ("nul", "# a\0b"),
        ] {
            let mut odd = req.clone();
            odd.id = id.into();
            odd.text = Some(format!("{heading}\n\noddword\n"));
            receive(&tree.config, &writer, odd).unwrap();
        }
        ingest::ingest(&tree.config, &writer).unwrap();
        let personal = open_reader(&tree.config.personal_db()).unwrap();
        let sessions: i64 = personal
            .query_row(
                "SELECT COUNT(*) FROM docs WHERE path LIKE 'sessions/screen/%' AND type = 'session' AND agent = 'screen' AND scope = 'personal'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        // The three pushed above, the first one, the colon title and the decoy. The planted file names its own type
        assert_eq!(sessions, 7);

        // An append has no place for the server's frontmatter, so a configured agent cannot use one
        let mut append = req.clone();
        append.append = true;
        append.prev_hash = Some("tail:1:1:abc".into());
        assert!(
            receive(&tree.config, &writer, append)
                .unwrap_err()
                .downcast_ref::<BadPush>()
                .is_some()
        );

        // A name the config does not list is refused, as before
        let mut unknown = req;
        unknown.agent = "pi".into();
        assert!(
            receive(&tree.config, &writer, unknown)
                .unwrap_err()
                .downcast_ref::<BadPush>()
                .is_some()
        );
        assert!(
            list_one(&tree.config, "pi:x")
                .unwrap_err()
                .downcast_ref::<BadPush>()
                .is_some()
        );
    }

    #[test]
    fn a_configured_agents_sessions_stay_out_of_what_does_not_name_the_agent() {
        let mut tree = Tree::new();
        tree.config.session_agents.push(SessionAgent {
            name: "screen".into(),
            scope: Scope::Personal,
            search: false,
        });
        let writer = Writer::open(&tree.config).unwrap();
        fs::create_dir_all(tree.config.vault.join("notes")).unwrap();
        fs::write(
            tree.config.vault.join("notes/kayak.md"),
            "---\ntitle: Kayak plan\n---\n\nthe zebrakayak plan for spring\n",
        )
        .unwrap();
        let push = Push {
            agent: "screen".to_string(),
            id: "hour-17".to_string(),
            hash: "h1".to_string(),
            mtime: 1,
            ignore: false,
            text: Some("# Screen activity\n\n## 14:00 Safari: Docs\n\nzebrakayak on a web page, with [[kayak]] in it\n".into()),
            started: Some("2026-12-08T17:00:00Z".into()),
            rules: Vec::new(),
            append: false,
            prev_hash: None,
        };
        receive(&tree.config, &writer, push).unwrap();
        ingest::ingest(&tree.config, &writer).unwrap();

        let all = Access::all();
        let found = |config: &Config, query: &str| -> Vec<String> {
            search_with(config, &writer, query, &Filters::default(), &all)
                .unwrap()
                .hits
                .into_iter()
                .map(|hit| hit.path)
                .collect()
        };
        let session = "sessions/screen/2026-12/hour-17.md".to_string();
        let note = "vault/notes/kayak.md".to_string();
        // A search that names no agent finds the note alone
        assert_eq!(found(&tree.config, "zebrakayak"), slice::from_ref(&note));
        // Naming the agent, or its folder, brings the session in
        assert_eq!(
            found(&tree.config, "zebrakayak [agent:screen]"),
            slice::from_ref(&session)
        );
        assert!(found(&tree.config, "zebrakayak path:sessions/screen/").contains(&session));
        // Every spelling the operators take asks for the agent, and none returns nothing
        for query in [
            "zebrakayak [agent: screen]",
            "zebrakayak [ agent:screen ]",
            "zebrakayak [agent:\"screen\"]",
            "zebrakayak [AGENT:Screen]",
            "zebrakayak path:\"sessions/screen/\"",
        ] {
            assert!(found(&tree.config, query).contains(&session), "{query}");
        }
        // A folder that only starts like the agent's is another folder, and a negation keeps the session out
        assert_eq!(
            found(&tree.config, "zebrakayak -[agent:screen]"),
            slice::from_ref(&note)
        );
        assert!(!found(&tree.config, "zebrakayak -path:sessions/screenshots").contains(&session));

        // The jump box of the web UI lists it only when asked
        let jump = |query: &str| -> Vec<String> {
            browse::complete(&tree.config, &all, query)
                .unwrap()
                .into_iter()
                .map(|row| row.path)
                .collect()
        };
        assert!(
            !jump("Screen act").contains(&session),
            "{:?}",
            jump("Screen act")
        );
        assert!(!jump("hour-17").contains(&session));
        assert!(jump("Screen [agent:screen]").contains(&session));

        // The link on screen is text, so the note gets no backlink from the stream
        let personal = open_reader(&tree.config.personal_db()).unwrap();
        let links: i64 = personal
            .query_row(
                "SELECT COUNT(*) FROM links l JOIN docs d ON d.id = l.src WHERE d.path = ?1",
                [&session],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(links, 0);

        // The changes list leaves it out too
        let changed =
            since::since(&tree.config, "2000-01-01T00:00:00Z", None, None, 50, &all).unwrap();
        assert!(
            changed.changes.iter().all(|change| change.path != session),
            "{:?}",
            changed.changes
        );

        // An agent the owner marked for search is found like any session
        tree.config.session_agents[0].search = true;
        let both = found(&tree.config, "zebrakayak");
        assert!(both.contains(&session) && both.contains(&note), "{both:?}");
        let changed =
            since::since(&tree.config, "2000-01-01T00:00:00Z", None, None, 50, &all).unwrap();
        assert!(changed.changes.iter().any(|change| change.path == session));
    }

    #[test]
    fn receive_writes_once_until_the_text_changes() {
        let tree = Tree::new();
        let writer = Writer::open(&tree.config).unwrap();
        let req = Push {
            agent: CLAUDE.to_string(),
            id: "abc-123".to_string(),
            hash: "h1".to_string(),
            mtime: 1,
            ignore: false,
            text: Some("hello\n".into()),
            started: Some("2026-10-01T00:00:00Z".into()),
            rules: Vec::new(),
            append: false,
            prev_hash: None,
        };
        let first = receive(&tree.config, &writer, req.clone()).unwrap();
        assert!(first.written);
        let again = receive(&tree.config, &writer, req.clone()).unwrap();
        assert!(!again.written);
        let mut changed = req;
        changed.hash = "h2".into();
        changed.mtime = 2;
        changed.text = Some("hello again\n".into());
        let third = receive(&tree.config, &writer, changed).unwrap();
        assert!(third.written);
        // A synchronous read queues behind the checkpoint, so it has landed once this returns
        writer
            .get_checkpoint(CHECKPOINT_SOURCE, "claude:abc-123")
            .unwrap();
        let listed = list_state(&tree.config).unwrap();
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].present, "the index has not read the archive yet");
        ingest::ingest(&tree.config, &writer).unwrap();
        let listed = list_state(&tree.config).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "claude:abc-123");
        assert_eq!(listed[0].hash, "h2");
        assert!(listed[0].present);
    }

    #[test]
    fn a_grown_session_sends_stores_and_indexes_only_its_new_turn() {
        let tree = Tree::new();
        let writer = Writer::open(&tree.config).unwrap();
        let home = &tree.opts.home;
        let jsonl = home.join(".claude/projects/-home-alice-Projects-webapp/big-50mb.jsonl");
        fs::write(&jsonl, big_session(home, 50, 1_000_000)).unwrap();
        assert!(fs::metadata(&jsonl).unwrap().len() > 50_000_000);
        let opts = Options {
            claude: tree.opts.claude.clone(),
            home: home.clone(),
            ..Options::default()
        };
        let sink = Recording {
            local: Local {
                config: &tree.config,
                writer: &writer,
            },
            pushes: Mutex::new(Vec::new()),
        };

        collect_into(&opts, &sink, None).unwrap();
        let first = sink.take("big-50mb");
        assert_eq!(first.len(), 1);
        assert!(!first[0].append);
        let raw = find_in_raw(&tree.config, CLAUDE, "big-50mb").unwrap();
        ingest::ingest_paths(&tree.config, &writer, slice::from_ref(&raw)).unwrap();
        let doc = format!(
            "sessions/claude/{}/big-50mb.md",
            month_of(first[0].started.as_deref())
        );
        let before = doc_chunks(&tree.config, &doc);
        let stored = fs::read(&raw).unwrap();
        let inode = fs::metadata(&raw).unwrap().ino();

        let mut file = fs::File::options().append(true).open(&jsonl).unwrap();
        Write::write_all(
            &mut file,
            turn(home, "and the zebra?", "the quokka").as_bytes(),
        )
        .unwrap();
        drop(file);
        touch(&jsonl, 10);
        let prepared = index::tests::prepared(&tree.config.raw_dir());
        collect_into(&opts, &sink, None).unwrap();

        let pushes = sink.take("big-50mb");
        assert_eq!(pushes.len(), 1);
        let text = pushes[0].text.clone().unwrap();
        assert!(pushes[0].append);
        assert_eq!(
            text,
            "\n## user\n\nand the zebra?\n\n## assistant\n\nthe quokka\n\n<!-- brain-updated: 2026-10-28T10:00:00Z -->\n"
        );

        let grown = fs::read(&raw).unwrap();
        assert_eq!(
            fs::metadata(&raw).unwrap().ino(),
            inode,
            "the file was replaced"
        );
        assert_eq!(grown, [stored.as_slice(), text.as_bytes()].concat());

        let after = doc_chunks(&tree.config, &doc);
        assert_eq!(after[..before.len()], before[..], "an old chunk changed");
        let new: Vec<_> = after[before.len()..].iter().map(|row| &row.3).collect();
        assert_eq!(new.len(), 1, "{new:?}");
        assert!(
            new[0].contains("zebra") && new[0].contains("quokka"),
            "{new:?}"
        );
        assert!(!new[0].contains("brain-updated"), "{new:?}");
        assert_eq!(
            index::tests::prepared(&tree.config.raw_dir()),
            prepared,
            "the append parsed the whole transcript"
        );

        // The watcher's event for the server's own append finds the index current
        let stats = ingest::ingest_paths(&tree.config, &writer, slice::from_ref(&raw)).unwrap();
        assert_eq!((stats.upserted, stats.skipped), (0, 1));
        assert_eq!(index::tests::prepared(&tree.config.raw_dir()), prepared);

        // A file that grew past what the index holds gets only its tail parsed
        let mut file = fs::File::options().append(true).open(&raw).unwrap();
        Write::write_all(&mut file, b"\n## user\n\nthe okapi\n").unwrap();
        drop(file);
        let stats = ingest::ingest_paths(&tree.config, &writer, slice::from_ref(&raw)).unwrap();
        assert_eq!(stats.upserted, 1);
        assert_eq!(index::tests::prepared(&tree.config.raw_dir()), prepared);
        let last = doc_chunks(&tree.config, &doc);
        assert!(last.last().unwrap().3.contains("okapi"), "{last:?}");
    }

    #[test]
    fn an_appended_session_moves_its_updated_and_a_reindex_agrees() {
        let tree = Tree::new();
        let writer = Writer::open(&tree.config).unwrap();
        let home = &tree.opts.home;
        let line = |kind: &str, text: &str, ts: &str| {
            let record = serde_json::json!({
                "type": kind,
                "cwd": format!("{}/Projects/webapp", home.display()),
                "timestamp": ts,
                "message": { "role": kind, "content": [{ "type": "text", "text": text }] },
            });
            format!("{record}\n")
        };
        let jsonl = home.join(".claude/projects/-home-alice-Projects-webapp/long-1.jsonl");
        let mut first = line("user", "first question", "2026-11-18T09:00:00Z");
        first.push_str(&line("assistant", "first answer", "2026-11-18T09:01:00Z"));
        fs::write(&jsonl, first).unwrap();
        let opts = Options {
            claude: tree.opts.claude.clone(),
            home: home.clone(),
            ..Options::default()
        };
        let sink = Recording {
            local: Local {
                config: &tree.config,
                writer: &writer,
            },
            pushes: Mutex::new(Vec::new()),
        };
        collect_into(&opts, &sink, None).unwrap();
        assert!(!sink.take("long-1")[0].append);
        let raw = find_in_raw(&tree.config, CLAUDE, "long-1").unwrap();
        ingest::ingest_paths(&tree.config, &writer, slice::from_ref(&raw)).unwrap();

        let mut file = fs::File::options().append(true).open(&jsonl).unwrap();
        let mut more = line("user", "second question", "2026-11-18T10:00:00Z");
        more.push_str(&line(
            "assistant",
            "second answer",
            "2026-11-18T10:05:00.250Z",
        ));
        Write::write_all(&mut file, more.as_bytes()).unwrap();
        drop(file);
        touch(&jsonl, 10);
        collect_into(&opts, &sink, None).unwrap();
        assert!(sink.take("long-1")[0].append);

        let doc = format!("sessions/{}", tree.config.sessions_source().rel(&raw));
        let at = |config: &Config| {
            let got = since::since(
                config,
                "2026-11-18T09:30:00Z",
                None,
                Some(SESSIONS),
                10,
                &Access::all(),
            )
            .unwrap();
            let rows: Vec<_> = got
                .changes
                .iter()
                .map(|change| (change.path.clone(), change.ts.clone()))
                .collect();
            rows
        };
        let appended = at(&tree.config);
        assert_eq!(
            appended,
            [(doc.clone(), "2026-11-18 10:05:00".to_string())],
            "{}",
            fs::read_to_string(&raw).unwrap()
        );

        let stored = fs::read_to_string(&raw).unwrap();
        assert!(
            stored.ends_with("\n\n<!-- brain-updated: 2026-11-18T10:05:00.250Z -->\n"),
            "{stored}"
        );
        // Each chunk holds no mark, and its offset still points at its text in the file
        let indexed = |config: &Config| {
            let conn = open_reader(&config.index_db()).unwrap();
            let mut stmt = conn
                .prepare(
                    "SELECT c.ordinal, c.text, c.byte_start FROM chunks c JOIN docs d ON d.id = c.doc_id
                     WHERE d.path = ?1 ORDER BY c.ordinal",
                )
                .unwrap();
            let rows: Vec<(i64, String, i64)> = stmt
                .query_map([&doc], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            let hits: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM session_fts WHERE session_fts MATCH '\"brain updated\"'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(hits, 0);
            rows
        };
        let incremental = indexed(&tree.config);
        assert!(incremental.len() >= 2, "{incremental:?}");
        for (_, text, start) in &incremental {
            assert!(!text.contains("brain-updated"), "{text}");
            let at = usize::try_from(*start).unwrap();
            assert!(stored[at..].starts_with(text.as_str()), "{text} at {at}");
        }

        drop(sink);
        drop(writer);
        ingest::reindex(&tree.config, Missing::Refuse).unwrap();
        assert_eq!(at(&tree.config), appended);
        let rebuilt: Vec<_> = indexed(&tree.config)
            .into_iter()
            .map(|(_, text, start)| (text, start))
            .collect();
        for (text, start) in &rebuilt {
            assert!(!text.contains("brain-updated"), "{text}");
            let at = usize::try_from(*start).unwrap();
            assert!(stored[at..].starts_with(text.as_str()), "{text} at {at}");
        }
    }

    #[test]
    fn tool_calls_after_a_summary_index_alike_through_appends_and_a_reindex() {
        let tree = Tree::new();
        let writer = Writer::open(&tree.config).unwrap();
        let home = &tree.opts.home;
        let cwd = format!("{}/Projects/webapp", home.display());
        let record = |kind: &str, content: serde_json::Value, ts: &str| {
            let record = serde_json::json!({
                "type": kind,
                "cwd": cwd,
                "timestamp": ts,
                "message": { "role": kind, "content": content },
            });
            format!("{record}\n")
        };
        let call = |id: &str, command: &str, ts: &str| {
            let input = serde_json::json!({ "command": command });
            record(
                "assistant",
                serde_json::json!([{ "type": "tool_use", "id": id, "name": "Bash", "input": input }]),
                ts,
            )
        };
        let result = |id: &str, output: &str, ts: &str| {
            record(
                "user",
                serde_json::json!([{ "type": "tool_result", "tool_use_id": id, "content": output }]),
                ts,
            )
        };
        let text = |kind: &str, text: &str, ts: &str| {
            record(
                kind,
                serde_json::json!([{ "type": "text", "text": text }]),
                ts,
            )
        };
        let jsonl = home.join(".claude/projects/-home-alice-Projects-webapp/tools.jsonl");
        fs::write(
            &jsonl,
            [
                text("user", "fix the report", "2026-11-18T09:00:00Z"),
                text("assistant", "looking", "2026-11-18T09:01:00Z"),
            ]
            .concat(),
        )
        .unwrap();
        let opts = Options {
            claude: tree.opts.claude.clone(),
            home: home.clone(),
            ..Options::default()
        };
        let sink = Recording {
            local: Local {
                config: &tree.config,
                writer: &writer,
            },
            pushes: Mutex::new(Vec::new()),
        };
        collect_into(&opts, &sink, None).unwrap();
        let raw = find_in_raw(&tree.config, CLAUDE, "tools").unwrap();
        ingest::ingest_paths(&tree.config, &writer, slice::from_ref(&raw)).unwrap();

        let summary = serde_json::json!({
            "type": "user",
            "isCompactSummary": true,
            "cwd": cwd,
            "timestamp": "2026-11-18T10:00:00Z",
            "message": { "role": "user", "content": "Summary:\n1. Primary Request and Intent: the ibexsummaryword report." },
        });
        let append = |lines: String, secs: u64| {
            let mut file = fs::File::options().append(true).open(&jsonl).unwrap();
            Write::write_all(&mut file, lines.as_bytes()).unwrap();
            drop(file);
            touch(&jsonl, secs);
            collect_into(&opts, &sink, None).unwrap();
            assert!(sink.take("tools").last().unwrap().append);
        };
        append(
            [
                format!("{summary}\n"),
                call("t1", "rg gazelletoolword", "2026-11-18T10:01:00Z"),
                result("t1", "gazelletoolword found", "2026-11-18T10:02:00Z"),
            ]
            .concat(),
            10,
        );
        append(
            [
                call("t2", "cat lemurtoolword.md", "2026-11-18T10:03:00Z"),
                result("t2", "lemurtoolword body", "2026-11-18T10:04:00Z"),
                text("assistant", "the report is fixed", "2026-11-18T10:05:00Z"),
            ]
            .concat(),
            20,
        );

        let stored = fs::read_to_string(&raw).unwrap();
        assert!(
            stored.contains("\n## summary at 2026-11-18T10:00:00Z\n"),
            "{stored}"
        );
        let doc = format!("sessions/{}", tree.config.sessions_source().rel(&raw));
        let indexed = |config: &Config| {
            let conn = open_reader(&config.index_db()).unwrap();
            let mut stmt = conn
                .prepare(
                    "SELECT c.text FROM chunks c JOIN docs d ON d.id = c.doc_id
                     WHERE d.path = ?1 ORDER BY c.ordinal",
                )
                .unwrap();
            let all: String = stmt
                .query_map([&doc], |row| row.get::<_, String>(0))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            for word in ["gazelletoolword", "lemurtoolword", "the report is fixed"] {
                assert!(all.contains(word), "{word}: {all}");
            }
            assert!(!all.contains("ibexsummaryword"), "{all}");
        };
        indexed(&tree.config);
        drop(sink);
        drop(writer);
        ingest::reindex(&tree.config, Missing::Refuse).unwrap();
        indexed(&tree.config);
    }

    #[test]
    fn an_appended_session_moves_to_the_top_of_recent_sessions_with_no_mark_in_it() {
        let tree = Tree::new();
        let writer = Writer::open(&tree.config).unwrap();
        let home = &tree.opts.home;
        let record = |kind: &str, text: &str, ts: &str| {
            let record = serde_json::json!({
                "type": kind,
                "cwd": format!("{}/Projects/webapp", home.display()),
                "timestamp": ts,
                "message": { "role": kind, "content": [{ "type": "text", "text": text }] },
            });
            format!("{record}\n")
        };
        let folder = home.join(".claude/projects/-home-alice-Projects-webapp");
        let older = folder.join("older.jsonl");
        let newer = folder.join("newer.jsonl");
        fs::write(
            &older,
            [
                record("user", "first question", "2026-11-18T09:00:00Z"),
                record("assistant", "first answer", "2026-11-18T09:01:00Z"),
            ]
            .concat(),
        )
        .unwrap();
        fs::write(
            &newer,
            [
                record("user", "other question", "2026-11-18T09:30:00Z"),
                record("assistant", "other answer", "2026-11-18T09:31:00Z"),
            ]
            .concat(),
        )
        .unwrap();
        let opts = Options {
            claude: tree.opts.claude.clone(),
            home: home.clone(),
            ..Options::default()
        };
        let sink = Recording {
            local: Local {
                config: &tree.config,
                writer: &writer,
            },
            pushes: Mutex::new(Vec::new()),
        };
        collect_into(&opts, &sink, None).unwrap();
        let raws: Vec<_> = ["older", "newer"]
            .iter()
            .map(|id| find_in_raw(&tree.config, CLAUDE, id).unwrap())
            .collect();
        ingest::ingest_paths(&tree.config, &writer, &raws).unwrap();
        let recent = || {
            let text =
                context::context_text(&tree.config, Some("webapp"), None, None, &Access::all())
                    .unwrap();
            let at = text
                .find("# Recent sessions")
                .unwrap_or_else(|| panic!("{text}"));
            let section = text[at..].to_string();
            assert!(!section.contains("brain-updated"), "{section}");
            section
        };
        let before = recent();
        assert!(
            before.find("other question") < before.find("first question"),
            "{before}"
        );

        let append = |text: String, secs: u64| {
            let mut file = fs::File::options().append(true).open(&older).unwrap();
            Write::write_all(&mut file, text.as_bytes()).unwrap();
            drop(file);
            touch(&older, secs);
            collect_into(&opts, &sink, None).unwrap();
            assert!(sink.take("older").last().unwrap().append);
        };
        append(
            [
                record("user", "second question", "2026-11-18T10:00:00Z"),
                record("assistant", "second answer", "2026-11-18T10:05:00Z"),
            ]
            .concat(),
            10,
        );
        let moved = recent();
        assert!(
            moved.find("second question") < moved.find("other question"),
            "{moved}"
        );
        assert!(moved.contains("  Last reply: second answer\n"), "{moved}");

        // The mark the first append ended with sits right before the summary heading of the next
        let summary = serde_json::json!({
            "type": "user",
            "isCompactSummary": true,
            "cwd": format!("{}/Projects/webapp", home.display()),
            "timestamp": "2026-11-18T10:20:00Z",
            "message": { "role": "user", "content": "Summary:\n1. Primary Request and Intent: ship the weekly report." },
        });
        append(
            [
                format!("{summary}\n"),
                record("user", "third question", "2026-11-18T10:30:00Z"),
            ]
            .concat(),
            20,
        );
        let stored =
            fs::read_to_string(find_in_raw(&tree.config, CLAUDE, "older").unwrap()).unwrap();
        assert!(
            stored.contains("-->\n\n## summary at 2026-11-18T10:20:00Z\n"),
            "{stored}"
        );
        let compacted = recent();
        let first: Vec<_> = compacted.lines().skip(2).take(3).collect();
        assert!(
            first[0].starts_with("- 2026-11-18 10:30, claude: "),
            "{compacted}"
        );
        assert_eq!(
            first[1..],
            [
                "  Summary at 10:20: ship the weekly report.",
                "  You: third question"
            ],
            "{compacted}"
        );
    }

    #[test]
    fn a_rewritten_session_goes_whole_and_indexes_as_a_fresh_ingest() {
        let tree = Tree::new();
        let writer = Writer::open(&tree.config).unwrap();
        let home = &tree.opts.home;
        let jsonl = home.join(".claude/projects/-home-alice-Projects-webapp/rewritten.jsonl");
        fs::write(&jsonl, big_session(home, 3, 100)).unwrap();
        let opts = Options {
            claude: tree.opts.claude.clone(),
            home: home.clone(),
            ..Options::default()
        };
        let sink = Recording {
            local: Local {
                config: &tree.config,
                writer: &writer,
            },
            pushes: Mutex::new(Vec::new()),
        };
        collect_into(&opts, &sink, None).unwrap();
        let raw = find_in_raw(&tree.config, CLAUDE, "rewritten").unwrap();
        ingest::ingest_paths(&tree.config, &writer, slice::from_ref(&raw)).unwrap();
        sink.take("rewritten");

        // A compaction rewrites the head, and the file grows past the old offset
        let compacted = [
            turn(home, "a compacted summary of the walrus", "noted"),
            big_session(home, 4, 100),
        ]
        .concat();
        fs::write(&jsonl, &compacted).unwrap();
        touch(&jsonl, 10);
        collect_into(&opts, &sink, None).unwrap();

        let pushes = sink.take("rewritten");
        assert_eq!(pushes.len(), 1);
        assert!(!pushes[0].append);
        assert!(pushes[0].text.as_deref().unwrap().contains("walrus"));
        ingest::ingest_paths(&tree.config, &writer, slice::from_ref(&raw)).unwrap();

        let fresh = Tree::new();
        let target = fresh
            .config
            .raw_dir()
            .join(raw.strip_prefix(tree.config.raw_dir()).unwrap());
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::copy(&raw, &target).unwrap();
        let fresh_writer = Writer::open(&fresh.config).unwrap();
        ingest::ingest(&fresh.config, &fresh_writer).unwrap();

        let doc = format!("sessions/{}", tree.config.sessions_source().rel(&raw));
        let texts = |config: &Config| {
            doc_chunks(config, &doc)
                .into_iter()
                .map(|(_, ordinal, heading, text)| (ordinal, heading, text))
                .collect::<Vec<_>>()
        };
        assert_ne!(texts(&tree.config).len(), 0);
        assert_eq!(texts(&tree.config), texts(&fresh.config));
    }

    #[test]
    fn a_call_that_never_gets_its_output_does_not_stop_the_session_syncing() {
        let tree = Tree::new();
        let writer = Writer::open(&tree.config).unwrap();
        let home = &tree.opts.home;
        let jsonl = home.join(".claude/projects/-home-alice-Projects-webapp/orphan.jsonl");
        fs::write(&jsonl, big_session(home, 2, 100)).unwrap();
        let opts = Options {
            claude: tree.opts.claude.clone(),
            home: home.clone(),
            ..Options::default()
        };
        let sink = Recording {
            local: Local {
                config: &tree.config,
                writer: &writer,
            },
            pushes: Mutex::new(Vec::new()),
        };
        collect_into(&opts, &sink, None).unwrap();
        sink.take("orphan");

        // The process died mid-tool, and the session went on in the same file
        let mut grown = claude_line(
            home,
            "assistant",
            &serde_json::json!([{ "type": "tool_use", "id": "toolu_lost", "name": "Bash",
                "input": { "command": "sleep 999" } }]),
        );
        grown += &turn(home, "where is the narwhal", "under the ice");
        let mut file = fs::File::options().append(true).open(&jsonl).unwrap();
        Write::write_all(&mut file, grown.as_bytes()).unwrap();
        drop(file);
        touch(&jsonl, 10);
        collect_into(&opts, &sink, None).unwrap();

        let pushes = sink.take("orphan");
        assert_eq!(pushes.len(), 1);
        assert!(pushes[0].append);
        let raw = find_in_raw(&tree.config, CLAUDE, "orphan").unwrap();
        let stored = fs::read_to_string(&raw).unwrap();
        assert!(
            stored.contains("narwhal") && stored.contains("under the ice"),
            "{stored}"
        );

        let mut file = fs::File::options().append(true).open(&jsonl).unwrap();
        Write::write_all(&mut file, turn(home, "and the yak", "asleep").as_bytes()).unwrap();
        drop(file);
        touch(&jsonl, 20);
        collect_into(&opts, &sink, None).unwrap();
        assert!(fs::read_to_string(&raw).unwrap().contains("asleep"));
    }

    #[test]
    fn a_full_send_with_a_new_head_and_the_old_end_bytes_parses_whole() {
        let tree = Tree::new();
        let writer = Writer::open(&tree.config).unwrap();
        let body = format!("\n\n## assistant\n\n{}\n", "filler words ".repeat(800));
        let full = Push {
            agent: CLAUDE.to_string(),
            id: "head-1".to_string(),
            hash: "h1".to_string(),
            mtime: 1,
            ignore: false,
            text: Some(format!("## user\n\nalpaca{body}")),
            started: Some("2026-10-01T00:00:00Z".into()),
            rules: Vec::new(),
            append: false,
            prev_hash: None,
        };
        receive(&tree.config, &writer, full.clone()).unwrap();
        let raw = find_in_raw(&tree.config, CLAUDE, "head-1").unwrap();
        ingest::ingest_paths(&tree.config, &writer, slice::from_ref(&raw)).unwrap();

        let resend = Push {
            hash: "h2".to_string(),
            text: Some(format!("## user\n\nbisons{body}\n## user\n\nmore\n")),
            ..full
        };
        receive(&tree.config, &writer, resend).unwrap();
        ingest::ingest_paths(&tree.config, &writer, slice::from_ref(&raw)).unwrap();

        let doc = format!("sessions/{}", tree.config.sessions_source().rel(&raw));
        let texts: String = doc_chunks(&tree.config, &doc)
            .into_iter()
            .map(|row| row.3)
            .collect();
        assert!(texts.contains("bisons"), "{texts}");
        assert!(!texts.contains("alpaca"), "{texts}");
    }

    #[test]
    fn the_pusher_is_noted_before_each_text_lands_and_never_for_an_empty_one() {
        let tree = Tree::new();
        let writer = Writer::open(&tree.config).unwrap();
        let whole = Push {
            agent: CLAUDE.to_string(),
            id: "s1".to_string(),
            hash: "h1".to_string(),
            mtime: 1,
            ignore: false,
            text: Some("hello\n".into()),
            started: Some("2026-10-01T00:00:00Z".into()),
            rules: Vec::new(),
            append: false,
            prev_hash: None,
        };
        let append = |stored: &str, text: &str| Push {
            text: Some(text.into()),
            append: true,
            prev_hash: Some(Tail::of(stored.as_bytes()).to_string()),
            ..whole.clone()
        };
        let cases = [
            (whole.clone(), vec![None]),
            (
                append("hello\n", "more\n"),
                vec![Some("hello\n".to_string())],
            ),
            (append("hello\nmore\n", ""), Vec::new()),
        ];
        for (req, want) in cases {
            let noted = Mutex::new(Vec::new());
            receive_as(&tree.config, &writer, &Access::all(), req, &|| {
                let stored = find_in_raw(&tree.config, CLAUDE, "s1");
                let text = stored.map(|file| fs::read_to_string(file).unwrap());
                noted.lock().unwrap().push(text);
            })
            .unwrap();
            assert_eq!(noted.into_inner().unwrap(), want);
        }
        assert_eq!(tree.raw("claude/2026-10/s1.md"), "hello\nmore\n");
    }

    #[test]
    fn an_append_whose_prev_hash_misses_the_stored_end_is_a_conflict() {
        let tree = Tree::new();
        let writer = Writer::open(&tree.config).unwrap();
        let full = Push {
            agent: CLAUDE.to_string(),
            id: "abc-123".to_string(),
            hash: "h1".to_string(),
            mtime: 1,
            ignore: false,
            text: Some("hello\n".into()),
            started: Some("2026-10-01T00:00:00Z".into()),
            rules: Vec::new(),
            append: false,
            prev_hash: None,
        };
        receive(&tree.config, &writer, full.clone()).unwrap();
        let append = Push {
            text: Some("more\n".into()),
            append: true,
            prev_hash: Some(Tail::of(b"something else\n").to_string()),
            ..full
        };
        let err = receive(&tree.config, &writer, append.clone()).unwrap_err();
        assert!(err.downcast_ref::<PushConflict>().is_some(), "{err:#}");
        assert_eq!(tree.raw("claude/2026-10/abc-123.md"), "hello\n");

        let ok = Push {
            prev_hash: Some(Tail::of(b"hello\n").to_string()),
            ..append
        };
        assert!(receive(&tree.config, &writer, ok).unwrap().written);
        assert_eq!(tree.raw("claude/2026-10/abc-123.md"), "hello\nmore\n");
    }
}
