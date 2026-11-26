use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::spool::{BRAIN_HEADER, Spool, SpooledWrite, Through, Unreachable, WriteStats, send};
use super::{
    CONNECT_TIMEOUT, DIRECT_TIMEOUT, Options, Push, PushConflict, PushResult, Seen, ServerStatus,
    Sink, Stats, WRITE_TIMEOUT, collect_agent, collect_into, external_id, no_redirects,
    transcript_into, with_token,
};
use crate::text::marks::CLAUDE;

/// Parse locally and POST each new or changed archive to `BRAIN_URL`. A push the server does not
/// take is spooled, and every run sends the spool first
pub fn push(base: &str, token: &str, opts: &Options) -> Result<Stats> {
    push_with(base, token, opts, Spool::from_env().as_ref())
}

pub fn push_with(base: &str, token: &str, opts: &Options, spool: Option<&Spool>) -> Result<Stats> {
    let mut remote = Remote::new(base, token);
    let mut flushed = Stats::default();
    if let Some(spool) = spool {
        spool.flush(&remote, &mut flushed);
    }
    if let Err(err) = remote.load() {
        if let Some(spool) = spool {
            spool.log("failed", "server", &format!("{err:#}"));
        }
        return Err(err);
    }
    let mut stats = collect_into(opts, &remote, spool)?;
    stats.flushed += flushed.flushed;
    stats.rejected += flushed.rejected;
    stats.failed += flushed.failed;
    Ok(stats)
}

/**
 * Push one Claude transcript, the way `push` does, without listing the server's checkpoints. The
 * server answers `written: false` for an archive it already has, so a repeat costs one request
 **/
pub fn push_transcript(
    base: &str,
    token: &str,
    home: &Path,
    transcript: &Path,
    spool: Option<&Spool>,
) -> Result<Stats> {
    let mut remote = Remote::new(base, token);
    if let Some(id) = transcript.file_stem().and_then(|stem| stem.to_str()) {
        remote.load_one(CLAUDE, id);
    }
    transcript_into(home, transcript, &remote, spool)
}

/// Asks the server to distill one pushed session. True when that queued a job
pub fn remote_distill(base: &str, token: &str, agent: &str, id: &str) -> Result<bool> {
    let url = format!("{}/api/distill", base.trim_end_matches('/'));
    let mut response = with_token(collect_agent().post(&url), token)
        .header("content-type", "application/json")
        .send(serde_json::to_vec(
            &serde_json::json!({ "agent": agent, "id": id }),
        )?)
        .map_err(|err| Unreachable(format!("{url}: {err}")))?;
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .read_to_string()
        .context("read brain server response")?;
    if status != 200 {
        return Err(ServerStatus { code: status, body }.into());
    }
    let reply: serde_json::Value = serde_json::from_str(&body)?;
    Ok(reply["queued"] == serde_json::json!(true))
}

/// Send the spool and read no sources
pub fn flush(base: &str, token: &str, spool: &Spool) -> Stats {
    let mut stats = Stats::default();
    spool.flush(&Remote::new(base, token), &mut stats);
    stats
}

/// Send the spooled agent writes, oldest first, while the server takes them
pub fn flush_writes(base: &str, token: &str, spool: &Spool) -> WriteStats {
    if !spool.has_writes() {
        return WriteStats::default();
    }

    let agent = collect_agent();
    spool.flush_writes(&|write| send(&agent, base, token, write))
}

/// Flushes the spool, then sends `write` before any other process can, or spools it
/// `bound` ends the whole call, and the flush gets at most `WRITE_TIMEOUT` of it
pub fn write_through(
    base: &str,
    token: &str,
    spool: &Spool,
    key: &str,
    write: &SpooledWrite,
    bound: Duration,
) -> Result<Through> {
    let started = Instant::now();
    let flush_end = started + bound.min(WRITE_TIMEOUT);
    let end = started + bound;
    let post = |until: Instant, write: &SpooledWrite| {
        let left = until.saturating_duration_since(Instant::now());
        let agent = no_redirects(left.max(Duration::from_millis(1)), CONNECT_TIMEOUT);
        send(&agent, base, token, write)
    };
    spool.write_through(
        &|write| post(flush_end, write),
        &|write| post(end, write),
        key,
        write,
    )
}

/// Sends one write now, for a CLI with no state folder to spool in. A direct write waits at least as
/// long as a CLI read, and a longer `bound` (a URL capture) wins
pub fn send_now(base: &str, token: &str, write: &SpooledWrite, bound: Duration) -> Result<String> {
    let agent = no_redirects(bound.max(DIRECT_TIMEOUT), CONNECT_TIMEOUT);
    send(&agent, base, token, write)
}

struct Remote {
    base: String,
    token: String,
    rows: HashMap<String, Seen>,
}

impl Remote {
    fn new(base: &str, token: &str) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
            rows: HashMap::new(),
        }
    }

    fn load(&mut self) -> Result<()> {
        self.rows = remote_state(&self.base, &self.token, None)?;
        Ok(())
    }

    /// A server that cannot answer leaves the rows empty, so the session goes whole
    fn load_one(&mut self, agent: &str, id: &str) {
        let external = external_id(agent, id);
        if let Ok(rows) = remote_state(&self.base, &self.token, Some(&external)) {
            self.rows = rows
                .into_iter()
                .filter(|(key, _)| *key == external)
                .collect();
        }
    }
}

impl Sink for Remote {
    fn checkpoint(&self, agent: &str, id: &str) -> Result<Option<Seen>> {
        Ok(self.rows.get(&external_id(agent, id)).cloned())
    }

    fn push(&self, req: Push) -> Result<PushResult> {
        remote_push(&self.base, &self.token, &req)
    }
}

fn remote_state(base: &str, token: &str, one: Option<&str>) -> Result<HashMap<String, Seen>> {
    let mut url = format!("{}/api/sessions", base.trim_end_matches('/'));
    if let Some(one) = one {
        // An id is letters, digits, `-`, `_` and the one `:`, none of which needs escaping
        url.push_str("?id=");
        url.push_str(one);
    }
    let (status, body) = send_get(&url, token)?;
    if status != 200 {
        bail!("brain server returned {status}: {body}");
    }
    let rows: Vec<Seen> = serde_json::from_str(&body)?;
    Ok(rows.into_iter().map(|row| (row.id.clone(), row)).collect())
}

fn remote_push(base: &str, token: &str, req: &Push) -> Result<PushResult> {
    let url = format!("{}/api/sessions", base.trim_end_matches('/'));
    let payload = serde_json::to_vec(req)?;
    let agent = collect_agent();
    let mut response = with_token(agent.post(&url), token)
        .header("content-type", "application/json")
        .send(payload)
        .context("brain server request")?;
    let status = response.status().as_u16();
    let from_brain = response.headers().contains_key(BRAIN_HEADER);
    let body = response
        .body_mut()
        .read_to_string()
        .context("read brain server response")?;
    if !from_brain {
        return Err(Unreachable(format!("{url} returned {status} without {BRAIN_HEADER}")).into());
    }

    if status == 409 && req.append {
        return Err(PushConflict.into());
    }

    if status != 200 {
        return Err(ServerStatus { code: status, body }.into());
    }
    Ok(serde_json::from_str(&body)?)
}

fn send_get(url: &str, token: &str) -> Result<(u16, String)> {
    let agent = collect_agent();
    let mut response = with_token(agent.get(url), token)
        .call()
        .context("brain server request")?;
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .read_to_string()
        .context("read brain server response")?;
    Ok((status, body))
}

#[cfg(test)]
mod tests {
    use crate::vault::session::spool;
    use std::fmt::Write as _;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant, SystemTime};
    use std::{fs, thread};

    use super::{Remote, push};
    use crate::store::db::Writer;
    use crate::testing::NO_WAIT;
    use crate::text::marks::CLAUDE;
    use crate::vault::session::receive::list_state;
    use crate::vault::session::spool::Spool;
    use crate::vault::session::tests::{CLAUDE_ID, Refusing, Scripted, Tree, log_of, run_spooled};
    use crate::vault::session::{
        CONNECT_TIMEOUT, Push, ServerStatus, Stats, collect_agent, collect_into,
    };
    use crate::{
        config,
        serve::{http, token},
    };

    #[test]
    fn the_collect_agent_sets_a_connect_timeout_so_an_outage_never_counts_against_a_write() {
        let agent = collect_agent();
        assert_eq!(agent.config().timeouts().connect, Some(CONNECT_TIMEOUT));
    }

    #[test]
    fn a_session_stays_spooled_while_the_server_is_down_and_is_flushed_when_it_is_back() {
        let tree = Tree::new();
        let state = tempfile::tempdir().unwrap();
        let spool = Spool::new(state.path().join("brain"));
        let sink = Scripted::default();
        sink.down.store(true, Ordering::SeqCst);

        let first = run_spooled(&tree, &sink, &spool);
        assert_eq!(first.spooled, 3, "{first:?}");
        assert_eq!(spool.status().count, 3);
        let file = state
            .path()
            .join(format!("brain/spool/claude/{CLAUDE_ID}.json"));
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(file.parent().unwrap()), 0o700);
        assert_eq!(mode(&state.path().join("brain/spool")), 0o700);

        let second = run_spooled(&tree, &sink, &spool);
        assert_eq!(second.spooled, 3, "{second:?}");
        assert_eq!(second.flushed, 0, "{second:?}");
        assert_eq!(spool.status().count, 3);
        assert_eq!(sink.ids(), Vec::<String>::new());

        sink.down.store(false, Ordering::SeqCst);
        let third = run_spooled(&tree, &sink, &spool);
        assert_eq!(third.flushed, 3, "{third:?}");
        assert_eq!(third.spooled, 0, "{third:?}");
        assert_eq!(spool.status().count, 0);
        assert!(!file.exists());
        assert!(sink.ids().contains(&format!("claude/{CLAUDE_ID}")));

        let log = log_of(&state.path().join("brain"));
        assert!(
            log.contains(&format!(" spooled claude/{CLAUDE_ID}")),
            "{log}"
        );
        assert!(
            log.contains(&format!(" flushed claude/{CLAUDE_ID}")),
            "{log}"
        );
        assert!(
            log.contains(&format!(" failed claude/{CLAUDE_ID} 502 Bad Gateway")),
            "{log}"
        );
        let stamp = log.split(' ').next().unwrap();
        assert!(stamp.ends_with('Z') && stamp.contains('T'), "{log}");
    }

    #[test]
    fn a_spooled_session_reaches_the_server_after_its_source_is_deleted() {
        let tree = Tree::new();
        let state = tempfile::tempdir().unwrap();
        let spool = Spool::new(state.path().join("brain"));
        let sink = Scripted::default();
        sink.down.store(true, Ordering::SeqCst);
        run_spooled(&tree, &sink, &spool);

        fs::remove_dir_all(tree.opts.claude.as_ref().unwrap()).unwrap();
        fs::remove_dir_all(tree.opts.codex.as_ref().unwrap()).unwrap();
        fs::remove_file(tree.opts.opencode.as_ref().unwrap()).unwrap();

        sink.down.store(false, Ordering::SeqCst);
        let stats = run_spooled(&tree, &sink, &spool);
        assert_eq!(stats.flushed, 3, "{stats:?}");
        assert!(sink.ids().contains(&format!("claude/{CLAUDE_ID}")));
        assert_eq!(spool.status().count, 0);
    }

    #[test]
    fn a_session_read_from_its_source_replaces_its_spooled_copy() {
        let tree = Tree::new();
        let state = tempfile::tempdir().unwrap();
        let spool = Spool::new(state.path().join("brain"));
        let down = Scripted::default();
        down.down.store(true, Ordering::SeqCst);
        run_spooled(&tree, &down, &spool);

        // The server is back, but the flush is skipped, as when it stops early
        let up = Scripted::default();
        collect_into(&tree.opts, &up, Some(&spool)).unwrap();
        assert_eq!(spool.status().count, 0);
        assert!(
            !state
                .path()
                .join("brain/spool/claude")
                .join(format!("{CLAUDE_ID}.json"))
                .exists()
        );
    }

    #[test]
    fn a_400_moves_one_spooled_file_aside_and_the_rest_still_flush() {
        let tree = Tree::new();
        let state = tempfile::tempdir().unwrap();
        let root = state.path().join("brain");
        let spool = Spool::new(root.clone());
        let down = Scripted::default();
        down.down.store(true, Ordering::SeqCst);
        run_spooled(&tree, &down, &spool);

        let sink = Scripted {
            refuse: Some(CLAUDE_ID),
            ..Scripted::default()
        };
        let mut stats = Stats::default();
        spool.flush(&sink, &mut stats);
        assert_eq!(stats.rejected, 1, "{stats:?}");
        assert_eq!(stats.flushed, 2, "{stats:?}");
        assert!(
            root.join(format!("spool/rejected/claude/{CLAUDE_ID}.json"))
                .is_file()
        );
        assert!(!root.join(format!("spool/claude/{CLAUDE_ID}.json")).exists());
        assert_eq!(spool.status().count, 0);
        assert_eq!(spool.status().rejected, 1);
        assert!(log_of(&root).contains(&format!(" rejected claude/{CLAUDE_ID} ")));
    }

    #[test]
    fn a_403_moves_one_spooled_session_aside_and_the_rest_still_flush() {
        let tree = Tree::new();
        let state = tempfile::tempdir().unwrap();
        let root = state.path().join("brain");
        let spool = Spool::new(root.clone());
        let down = Scripted::default();
        down.down.store(true, Ordering::SeqCst);
        assert_eq!(run_spooled(&tree, &down, &spool).spooled, 3);

        let sink = Scripted {
            forbid: Some(CLAUDE_ID),
            ..Scripted::default()
        };
        let mut stats = Stats::default();
        spool.flush(&sink, &mut stats);
        assert_eq!(
            (stats.flushed, stats.rejected, stats.failed),
            (2, 1, 0),
            "{stats:?}"
        );
        assert_eq!(sink.ids().len(), 2, "{:?}", sink.ids());
        assert!(
            root.join(format!("spool/rejected/claude/{CLAUDE_ID}.json"))
                .is_file()
        );
        assert_eq!(spool.status().count, 0);
        assert_eq!(spool.status().rejected, 1);
        assert!(log_of(&root).contains(&format!(" rejected claude/{CLAUDE_ID} ")));
    }

    /// A token that expired refuses every session, so a 401 keeps them all for the next run
    #[test]
    fn a_401_or_a_429_never_moves_a_spooled_session_aside() {
        for code in [401, 429] {
            let status = ServerStatus {
                code,
                body: String::new(),
            };
            assert!(!spool::bad_payload(&status.into()), "{code}");
        }
    }

    #[test]
    fn a_direct_push_the_server_forbids_is_never_spooled() {
        let tree = Tree::new();
        let state = tempfile::tempdir().unwrap();
        let root = state.path().join("brain");
        let spool = Spool::new(root.clone());
        let sink = Scripted {
            forbid: Some(CLAUDE_ID),
            ..Scripted::default()
        };

        let stats = collect_into(&tree.opts, &sink, Some(&spool)).unwrap();
        assert_eq!((stats.failed, stats.spooled), (1, 0), "{stats:?}");
        assert_eq!(spool.status().count, 0);
        assert!(!root.join(format!("spool/claude/{CLAUDE_ID}.json")).exists());
        let log = log_of(&root);
        assert!(
            log.contains(&format!(" failed claude/{CLAUDE_ID} ")),
            "{log}"
        );
        assert!(!log.contains(" spooled "), "{log}");
    }

    #[test]
    fn an_unwritable_state_folder_is_logged_and_the_other_sessions_are_pushed() {
        let tree = Tree::new();
        let state = tempfile::tempdir().unwrap();
        let blocked = state.path().join("file");
        fs::write(&blocked, "").unwrap();
        let spool = Spool::new(blocked.join("brain"));
        let sink = Scripted {
            refuse: Some(CLAUDE_ID),
            ..Scripted::default()
        };

        let stats = collect_into(&tree.opts, &sink, Some(&spool)).unwrap();
        assert_eq!(stats.spooled, 0, "{stats:?}");
        assert_eq!(stats.failed, 1, "{stats:?}");
        assert!(stats.written >= 1, "{stats:?}");
        assert!(sink.ids().iter().any(|id| id.starts_with("codex/")));
    }

    #[test]
    fn a_proxy_404_to_a_spooled_push_keeps_the_session_spooled() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 8192];
            let _ = stream.read(&mut buf);
            let _ = stream
                .write_all(b"HTTP/1.1 404 X\r\ncontent-length: 4\r\nconnection: close\r\n\r\nnope");
        });
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path().join("spool"));
        let push = Push {
            agent: CLAUDE.to_string(),
            id: "abc-123".to_string(),
            hash: "h1".to_string(),
            mtime: 1,
            ignore: false,
            text: Some("hello\n".into()),
            started: None,
            rules: Vec::new(),
            append: false,
            prev_hash: None,
        };
        spool.store(&push).unwrap();
        let mut stats = Stats::default();
        spool.flush(&Remote::new(&base, "t"), &mut stats);
        server.join().unwrap();
        assert_eq!(stats.rejected, 0, "{stats:?}");
        assert_eq!(stats.failed, 1, "{stats:?}");
        assert_eq!(spool.status().count, 1);
    }

    #[test]
    fn a_rejected_push_is_counted_and_the_run_goes_on() {
        let tree = Tree::new();
        let stats = collect_into(&tree.opts, &Refusing, None).unwrap();
        assert_eq!(stats.sessions, 3, "{stats:?}");
        assert_eq!(stats.failed, 5, "{stats:?}");
        assert_eq!(stats.written, 0, "{stats:?}");
    }

    #[test]
    fn a_new_session_reaches_the_server_once_and_a_changed_one_is_sent_again() {
        let tree = Tree::new();
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let data = dir.path().join("data");
        fs::create_dir_all(&vault).unwrap();
        fs::create_dir_all(&data).unwrap();
        let config = config::parse(&format!(
            r#"
vault = "{vault}"
data_dir = "{data}"
[[sources]]
name = "vault"
path = "{vault}"
glob = "**/*.md"
scope = "global"
read_only = false
"#,
            vault = vault.display(),
            data = data.display(),
        ))
        .unwrap();
        let acl = dir.path().join("acl.toml");
        fs::write(
            &acl,
            "[client.owner]\ngrants = [{ scope = \"*\", perm = \"admin\" }]\n",
        )
        .unwrap();
        let token = token::add(&config, "owner").unwrap();
        let writer = Writer::open(&config).unwrap();
        let server =
            http::spawn(config.clone(), writer, &acl, "127.0.0.1:0".parse().unwrap()).unwrap();

        let first = push(&server.base(), &token, &tree.opts).unwrap();
        assert_eq!(first.written, 3, "{first:?}");
        assert_eq!(first.ignored, 2, "{first:?}");
        let claude = config
            .raw_dir()
            .join("claude/2026-10/a1b2c3d4-0000-4000.md");
        let original = fs::read_to_string(&claude).unwrap();
        assert!(original.contains("project: webapp\n"), "{original}");
        assert!(!tree.config.raw_dir().exists());

        // A push queues its checkpoint and replies before the writer commits it, so the test waits
        let deadline = Instant::now() + NO_WAIT;
        while list_state(&config).unwrap().len() < 5 {
            assert!(Instant::now() < deadline, "the checkpoints never landed");
            thread::sleep(Duration::from_millis(10));
        }
        let again = push(&server.base(), &token, &tree.opts).unwrap();
        assert_eq!(again.written, 0, "{again:?}");
        assert_eq!(again.skipped, 5, "{again:?}");

        let file = tree
            .opts
            .home
            .join(".claude/projects/-home-alice-Projects-webapp/a1b2c3d4-0000-4000.jsonl");
        let mut text = fs::read_to_string(&file).unwrap();
        let _ = write!(
            text,
            r#"
{{"sessionId":"a1b2c3d4-0000-4000-8000-000000000001","cwd":"{}/Projects/webapp","type":"user","timestamp":"2026-10-28T11:00:00Z","message":{{"role":"user","content":"zebra-unique follow up"}}}}
"#,
            tree.opts.home.display()
        );
        fs::write(&file, text).unwrap();
        let later = SystemTime::now() + Duration::from_secs(5);
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(later)
            .unwrap();

        let third = push(&server.base(), &token, &tree.opts).unwrap();
        assert_eq!(third.written, 1, "{third:?}");
        let updated = fs::read_to_string(&claude).unwrap();
        assert!(updated.contains("zebra-unique"), "{updated}");
        assert_ne!(updated, original);
    }
}
