use std::fmt::{Display, Formatter};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::{fmt, fs};

use anyhow::{Context, Result};

use super::render::{render, render_turns};
use super::spool::forbidden;
use super::tail::updated_mark;
use super::{Builder, Cx, Line, Push, PushConflict, SKIPPED_HASH, Session, hash};
use crate::store::index::{Tail, len64};
use crate::text::redact;
use crate::vault::repo::repo_for_path;

impl Cx<'_> {
    /// True when the session is unchanged since the last run, so it is never read again
    pub(crate) fn unchanged(&mut self, agent: &str, id: &str, mtime: i64) -> Result<bool> {
        let Some(seen) = self.sink.checkpoint(agent, id)? else {
            return Ok(false);
        };
        if seen.mtime != mtime {
            return Ok(false);
        }
        if seen.hash != SKIPPED_HASH && !seen.present {
            return Ok(false);
        }
        self.stats.skipped += 1;
        Ok(true)
    }

    /// Sessions their agent archived, which are never read, so a later unarchive collects them
    pub(crate) fn archived(&mut self, count: usize) {
        self.stats.archived += count;
    }

    /// A session with nothing to archive. The checkpoint keeps the next run from reading it again
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the session parsers end a match arm returning Result with it"
    )]
    pub(crate) fn ignore(&mut self, agent: &str, id: &str, mtime: i64) -> Result<()> {
        self.stats.ignored += 1;
        let pushed = self.sink.push(Push {
            agent: agent.to_string(),
            id: id.to_string(),
            hash: SKIPPED_HASH.to_string(),
            mtime,
            ignore: true,
            text: None,
            started: None,
            rules: Vec::new(),
            append: false,
            prev_hash: None,
        });
        match pushed {
            Ok(_) => {
                self.unspool(agent, id);
                Ok(())
            }
            Err(err) => {
                self.failed(agent, id, &err, None);
                Ok(())
            }
        }
    }

    /// A session whose directory belongs to no repo is scratch work, so it is counted and dropped
    pub(crate) fn store(&mut self, session: &Session, hash: String, mtime: i64) -> Result<()> {
        self.store_from(session, hash, mtime, None)
    }

    /// `resume` is where a later run picks the JSONL file up, its offset and the sha of the bytes
    /// before it, and goes into the checkpoint with the end of the text sent
    fn store_from(
        &mut self,
        session: &Session,
        hash: String,
        mtime: i64,
        resume: Option<(u64, String)>,
    ) -> Result<()> {
        let project = session
            .cwd
            .as_deref()
            .and_then(|cwd| repo_for_path(Path::new(cwd), &self.home))
            .or_else(|| session.project.clone());
        let Some(project) = project else {
            return self.ignore(&session.agent, &session.id, mtime);
        };

        self.stats.sessions += 1;
        self.stats.unknown += session.counts.unknown;
        self.stats.dropped += session.counts.dropped;
        self.stats.truncated += session.counts.truncated;

        let scanned = redact::redact(&render(session, &project));
        self.stats.redacted += scanned.rules.len();
        let hash = match resume {
            Some((offset, window)) => Resume {
                offset,
                window,
                sent: Tail::of(scanned.text.as_bytes()),
            }
            .to_string(),
            None => hash,
        };
        let req = Push {
            agent: session.agent.clone(),
            id: session.id.clone(),
            hash,
            mtime,
            ignore: false,
            text: Some(scanned.text),
            started: session.started.clone(),
            rules: scanned.rules,
            append: false,
            prev_hash: None,
        };
        match self.sink.push(req.clone()) {
            Ok(result) => {
                if result.written {
                    self.stats.written += 1;
                } else {
                    self.stats.skipped += 1;
                }
                self.unspool(&req.agent, &req.id);
                Ok(())
            }
            Err(err) => {
                self.failed(&req.agent, &req.id, &err, Some(&req));
                Ok(())
            }
        }
    }

    /**
     * One JSONL session that changed: only the lines past the last push when the file still holds
     * what that push read, else the whole file. `parse` turns the whole text into a builder and
     * `line` reads one record into one
     **/
    pub(crate) fn jsonl(
        &mut self,
        file: &Path,
        (agent, id, mtime): (&str, &str, i64),
        parse: &dyn Fn(&str) -> Builder,
        line: Line,
    ) -> Result<()> {
        if self.append(file, (agent, id, mtime), line)? {
            return Ok(());
        }

        let bytes = fs::read(file).with_context(|| format!("read {}", file.display()))?;
        let builder = parse(&String::from_utf8_lossy(&bytes));
        // A call still waiting for its output, or a line still being written, changes on the next read
        let resume = (builder.quiet() && bytes.ends_with(b"\n")).then(|| {
            let offset = len64(bytes.len());
            (offset, window(&bytes))
        });
        match builder.finish() {
            Some(session) => self.store_from(&session, hash(&bytes), mtime, resume),
            None => self.ignore(agent, id, mtime),
        }
    }

    /// True when the push of the new lines was sent or failed, false when the whole file must go
    fn append(
        &mut self,
        file: &Path,
        (agent, id, mtime): (&str, &str, i64),
        line: Line,
    ) -> Result<bool> {
        let Some(seen) = self.sink.checkpoint(agent, id)? else {
            return Ok(false);
        };
        let Some(resume) = Resume::parse(&seen.hash).filter(|_| seen.present) else {
            return Ok(false);
        };
        let Some((before, rest)) = resume.read(file)? else {
            return Ok(false);
        };

        let mut builder = Builder::new(agent, id);
        let (mut quiet, mut turns, mut at, mut updated) = (0, 0, 0, None);
        for record in rest.split_inclusive(|byte| *byte == b'\n') {
            if !record.ends_with(b"\n") {
                break;
            }

            at += record.len();
            let text = String::from_utf8_lossy(record);
            if !text.trim().is_empty() {
                builder.record();
                line(&mut builder, text.trim_end_matches(['\n', '\r']));
            }
            if builder.quiet() {
                quiet = at;
                (turns, updated) = builder.progress();
            }
        }
        if quiet == 0 {
            return Ok(true);
        }

        let counts = builder.session.counts;
        let mut session = builder.session;
        session.turns.truncate(turns);
        self.stats.sessions += 1;
        self.stats.unknown += counts.unknown;
        self.stats.dropped += counts.dropped;
        self.stats.truncated += counts.truncated;

        let mut text = String::new();
        render_turns(&session.turns, &mut text);
        if let Some(updated) = updated.filter(|_| !text.is_empty()) {
            text.push_str(&updated_mark(&updated));
        }
        let scanned = redact::redact(&text);
        self.stats.redacted += scanned.rules.len();
        let read = [before.as_slice(), &rest[..quiet]].concat();
        let sent = if scanned.text.is_empty() {
            resume.sent.clone()
        } else {
            Tail::after(resume.sent.len, scanned.text.as_bytes())
        };
        let next = Resume {
            offset: resume.offset + len64(quiet),
            window: window(&read),
            sent,
        };
        let req = Push {
            agent: agent.to_string(),
            id: id.to_string(),
            hash: next.to_string(),
            // Lines past the cut wait for a tool's output, so the next run reads the file again
            mtime: if quiet == rest.len() { mtime } else { 0 },
            ignore: false,
            text: Some(scanned.text),
            started: None,
            rules: scanned.rules,
            append: true,
            prev_hash: Some(resume.sent.to_string()),
        };
        match self.sink.push(req) {
            Ok(result) => {
                if result.written {
                    self.stats.written += 1;
                } else {
                    self.stats.skipped += 1;
                }
                self.unspool(agent, id);
                Ok(true)
            }
            Err(err) if err.downcast_ref::<PushConflict>().is_some() => {
                self.stats.sessions -= 1;
                Ok(false)
            }
            // The source still holds the lines, and the checkpoint did not move, so the next run sends them
            Err(err) => {
                self.failed(agent, id, &err, None);
                Ok(true)
            }
        }
    }

    /// The source was read in this run, so it wins over the spooled copy
    fn unspool(&self, agent: &str, id: &str) {
        if let Some(spool) = self.spool {
            spool.remove(agent, id);
        }
    }

    /// A failed push is counted, logged and spooled, so the run goes on and the server gets the
    /// session on a later run, even if the source file is gone by then
    fn failed(&mut self, agent: &str, id: &str, err: &anyhow::Error, req: Option<&Push>) {
        self.stats.failed += 1;
        let subject = format!("{agent}/{id}");
        eprintln!("collect: push {subject} failed: {err:#}");
        let Some(spool) = self.spool else {
            return;
        };
        spool.log("failed", &subject, &format!("{err:#}"));
        let Some(req) = req.filter(|_| !forbidden(err)) else {
            return;
        };
        match spool.store(req) {
            Ok(()) => {
                self.stats.spooled += 1;
                spool.log("spooled", &subject, "");
            }
            Err(err) => {
                eprintln!("collect: cannot spool {subject}: {err:#}");
                spool.log("failed", &subject, &format!("spool: {err:#}"));
            }
        }
    }

    pub(crate) fn at_limit(&self, seen: usize) -> bool {
        self.limit.is_some_and(|limit| seen >= limit)
    }
}

/// Bytes before a JSONL offset whose sha shows the file was not rewritten up to it
const WINDOW_BYTES: usize = 4096;

fn window(read: &[u8]) -> String {
    hash(&read[read.len().saturating_sub(WINDOW_BYTES)..])
}

/**
 * The checkpoint of a JSONL session the collector can resume: the offset it read up to, the sha
 * of the bytes before that offset, and the end of the transcript it sent, which the next append
 * names as its `prev_hash`
 **/
#[derive(Debug, Clone, PartialEq, Eq)]
struct Resume {
    offset: u64,
    window: String,
    sent: Tail,
}

impl Resume {
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.strip_prefix("jsonl:")?.splitn(3, ':');
        let offset = parts.next()?.parse().ok()?;
        let window = parts.next()?.to_string();
        let sent = Tail::parse(parts.next()?)?;
        Some(Self {
            offset,
            window,
            sent,
        })
    }

    /// The bytes before the offset and every byte after it, `None` when the file is shorter or
    /// was rewritten before the offset, as a compaction does
    fn read(&self, file: &Path) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        let mut handle =
            fs::File::open(file).with_context(|| format!("open {}", file.display()))?;
        if handle.metadata()?.len() < self.offset {
            return Ok(None);
        }

        let start = self.offset.saturating_sub(len64(WINDOW_BYTES));
        let mut before = vec![0; usize::try_from(self.offset - start)?];
        handle.seek(SeekFrom::Start(start))?;
        handle.read_exact(&mut before)?;
        if hash(&before) != self.window {
            return Ok(None);
        }

        let mut rest = Vec::new();
        handle.read_to_end(&mut rest)?;
        Ok(Some((before, rest)))
    }
}

impl Display for Resume {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "jsonl:{}:{}:{}", self.offset, self.window, self.sent)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::store::db::Writer;
    use crate::text::marks::CLAUDE;
    use crate::vault::session::tests::Tree;
    use crate::vault::session::{collect_with, find_in_raw};

    #[test]
    fn collects_every_agent_then_writes_nothing_on_a_second_run() {
        let tree = Tree::new();

        let first = tree.run();
        assert_eq!(first.sessions, 3, "{first:?}");
        assert_eq!(first.written, 3, "{first:?}");
        assert_eq!(first.skipped, 0, "{first:?}");
        assert_eq!(first.ignored, 2, "{first:?}");
        assert_eq!(first.unknown, 9, "{first:?}");
        assert!(first.redacted >= 1, "{first:?}");

        let again = tree.run();
        assert_eq!(again.written, 0, "{again:?}");
        assert_eq!(again.sessions, 0, "{again:?}");
        assert_eq!(again.skipped, 5, "{again:?}");
    }

    #[test]
    fn maps_each_session_to_its_repo_and_redacts_the_secret() {
        let tree = Tree::new();
        tree.run();

        let claude = tree.raw("claude/2026-10/a1b2c3d4-0000-4000.md");
        assert!(claude.contains("project: webapp\n"), "{claude}");
        assert!(claude.contains("agent: claude\n"), "{claude}");
        assert!(!claude.contains(&tree.secret), "{claude}");
        assert!(claude.contains("[REDACTED:github-pat]"), "{claude}");

        let codex = tree.raw("codex/2026-10/01900000-0000-7000-8000-000000000002.md");
        assert!(codex.contains("project: webapp\n"), "{codex}");
        assert!(codex.contains("### tool: exec_command"), "{codex}");

        let opencode = tree.raw("opencode/2026-10/ses_0a1b2c3d4e5fAbCdEfGhIjKl01.md");
        assert!(opencode.contains("project: webapp\n"), "{opencode}");
        assert!(opencode.contains("## user\n\nReview PR 42"), "{opencode}");

        assert!(
            find_in_raw(&tree.config, CLAUDE, "c0ffee00-dead-beef").is_none(),
            "a tmp session was archived"
        );
    }

    #[test]
    fn collects_grok_sessions_by_cwd_and_sends_nothing_the_second_time() {
        let tree = Tree::new();
        let home = tree.opts.home.clone();
        let sessions = home.join(".grok/sessions");
        let fixture = include_str!("../../../tests/fixtures/sessions/grok.jsonl");
        for (folder, id) in [
            (
                format!("{}/.worktrees/shop/gh-issue-9", home.display()),
                "g1",
            ),
            (
                format!("{}/.grok/worktrees/webapp/subagent-1a2b", home.display()),
                "g2",
            ),
        ] {
            let dir = sessions.join(folder.replace('/', "%2F")).join(id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("updates.jsonl"), fixture).unwrap();
        }

        let mut opts = tree.opts.clone();
        opts.claude = None;
        opts.codex = None;
        opts.opencode = None;
        opts.grok = Some(sessions);
        let writer = Writer::open(&tree.config).unwrap();

        let first = collect_with(&tree.config, &opts, &writer).unwrap();
        assert_eq!(first.written, 2, "{first:?}");
        assert_eq!(first.unknown, 6, "{first:?}");
        assert_eq!(first.dropped, 4, "{first:?}");
        assert!(tree.raw("grok/2026-10/g1.md").contains("project: shop\n"));
        assert!(tree.raw("grok/2026-10/g2.md").contains("project: webapp\n"));

        let again = collect_with(&tree.config, &opts, &writer).unwrap();
        assert_eq!(again.written, 0, "{again:?}");
        assert_eq!(again.skipped, 2, "{again:?}");
    }

    #[test]
    fn the_limit_stops_after_one_session_per_agent() {
        let mut tree = Tree::new();
        tree.opts.limit = Some(1);
        let stats = tree.run();
        assert_eq!(stats.sessions + stats.ignored, 3, "{stats:?}");
    }
}
