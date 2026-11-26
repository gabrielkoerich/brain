//! The repo map a session starts with. It reads `code.db` and waits for no indexer and no network

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{env, thread};

use anyhow::{Result, bail};
use rusqlite::Connection;

use super::map::{render, tokens};
use super::{CodeIndex, Inline, git, indexable, open_reader};

/// The tokens of the map a session starts with, header lines included
const START_BUDGET: usize = 1024;
/// The hook prints its answer by this time, counted from its start
const START_LIMIT: Duration = Duration::from_millis(300);
/// Replaces `START_LIMIT`, in milliseconds. Tests that read the map raise it, so a loaded machine
/// still gets one
const START_LIMIT_ENV: &str = "BRAIN_MAP_WAIT_MS";
/// Each git call of the hook ends within this. It is past `START_LIMIT`, so a stuck git reads as a
/// timeout and not as a directory outside a repo
const START_GIT: Duration = Duration::from_secs(2);
/// The files the branch changed and the files of the last commits that raise the ranking of their
/// neighbours, at most. A few recent files only, so a big first commit does not dilute the focus
const CHANGED_MAX: usize = 30;
const RECENT_MAX: usize = 10;
/// Directories named in the summary line
const DIRS_MAX: usize = 8;
/// A reason in `repo map unavailable (<reason>)` is cut to this
const REASON_CHARS: usize = 120;

/// The map of a session, computed on a thread so the hook can stop waiting at its limit
pub struct StartMap {
    answer: mpsc::Receiver<Result<Option<String>>>,
    deadline: Instant,
}

/// Starts the map of the repo that holds `dir`. The work runs beside the caller
pub fn start_map(dir: PathBuf) -> StartMap {
    let (send, answer) = mpsc::channel();
    let deadline = Instant::now() + start_limit();
    thread::spawn(move || {
        let map = CodeIndex::local().and_then(|index| index.session_map(&dir, START_BUDGET));
        let _ = send.send(map);
    });
    StartMap { answer, deadline }
}

fn start_limit() -> Duration {
    env::var(START_LIMIT_ENV)
        .ok()
        .and_then(|millis| millis.trim().parse().ok())
        .map_or(START_LIMIT, Duration::from_millis)
}

impl StartMap {
    /// The text to inject, None outside a git work tree. Every failure is a one line text, so the
    /// session starts the same
    pub fn finish(self) -> Option<String> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        match self.answer.recv_timeout(left) {
            Ok(Ok(map)) => map,
            Ok(Err(err)) => Some(unavailable(&format!("{err:#}"))),
            Err(mpsc::RecvTimeoutError::Timeout) => Some(unavailable("timeout")),
            Err(mpsc::RecvTimeoutError::Disconnected) => Some(unavailable("internal error")),
        }
    }
}

fn unavailable(reason: &str) -> String {
    let reason: String = reason
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(REASON_CHARS)
        .collect();
    format!("repo map unavailable ({reason})")
}

impl CodeIndex {
    /**
     * The map for the first turn of a session in the repo that holds `dir`, or None outside a git
     * work tree. A repo no view has seen gets one line and a detached indexer. Any other repo gets
     * a header, a summary of its folders and the ranked definitions, raised toward the edited files,
     * the files the branch changed against the default branch and the files of the last commits.
     * An index that is behind goes to the background indexer, and the map lists the files it
     * already has, so a session start never parses or writes
     **/
    pub fn session_map(&self, dir: &Path, budget: usize) -> Result<Option<String>> {
        // A raised limit raises the git calls with it, so a slow git is not read as no repo
        let deadline = Instant::now() + START_GIT.max(start_limit());
        let Some((top, repo)) = git::discover(dir, deadline) else {
            // A git that ran out of time says nothing about the directory
            if Instant::now() >= deadline {
                bail!("timeout");
            }

            return Ok(None);
        };
        let reader = open_reader(&self.db)?;
        if !seen(reader.as_ref(), &top, &repo)? {
            drop(reader);
            self.index_later(&top, Duration::ZERO);
            let files = git::ls_files(&top, deadline).map(|files| {
                files
                    .keys()
                    .filter(|path| indexable(path).is_some())
                    .count()
            });
            return Ok(Some(match files {
                Ok(files) => format!(
                    "repo map: indexing started ({files} files), use grep until the map, where, refs and related tools answer"
                ),
                Err(_) => "repo map: indexing started, use grep until the map, where, refs and related tools answer".to_string(),
            }));
        }
        drop(reader);

        let (branch, changed, recent) = thread::scope(|scope| {
            let branch = scope.spawn(|| git::branch(&top, deadline));
            let changed = scope.spawn(|| git::branch_files(&top, deadline));
            let recent = git::recent_files(&top, deadline);
            (
                branch.join().unwrap_or_default(),
                changed.join().unwrap_or_default(),
                recent,
            )
        });
        let mut seen = HashSet::new();
        let focus: Vec<String> = changed
            .into_iter()
            .take(CHANGED_MAX)
            .chain(recent.into_iter().take(RECENT_MAX))
            .filter(|path| seen.insert(path.clone()))
            .collect();

        let snap = self.snapshot(&top, &focus, Inline::Never)?;
        if snap.files().is_empty() {
            return Ok(Some(unavailable("no files the code index reads")));
        }

        if snap.ready() == 0 {
            return Ok(Some(format!(
                "repo map: indexing is running ({} files), use grep until the map, where, refs and related tools answer",
                snap.files().len()
            )));
        }

        let ranked = self.ranked(&snap, &snap.focus, &HashSet::new())?;
        let head = &snap.view.head;
        let head = if head.is_empty() {
            "no commit"
        } else {
            &head[..head.len().min(7)]
        };
        let name = repo_name(&snap.view.repo, snap.worktree());
        let branch = if branch.is_empty() {
            "detached"
        } else {
            &branch
        };
        let head_line = format!(
            "repo {name} @ {branch} ({head}, {} dirty files) · {} · more: map/where/refs/related\n{}\n",
            snap.dirty().len(),
            snap.status().replacen("index: ", "index ", 1),
            folders(snap.files()),
        );
        let body = render(
            &snap,
            &ranked,
            budget.saturating_sub(tokens(&head_line)),
            "",
        )?;
        Ok(Some(format!("{head_line}{body}")))
    }
}

/// A view of this worktree or of the repo is stored, so the repo was indexed once
fn seen(conn: Option<&Connection>, top: &Path, repo: &Path) -> Result<bool> {
    let Some(conn) = conn else {
        return Ok(false);
    };
    Ok(conn
        .prepare_cached("SELECT 1 FROM views WHERE worktree = ?1 OR repo = ?2 LIMIT 1")?
        .exists(rusqlite::params![
            top.to_string_lossy(),
            repo.to_string_lossy()
        ])?)
}

/// The repo's own name, which a worktree folder like `gh-issue-9-fix` does not give
fn repo_name(repo: &Path, top: &Path) -> String {
    let dir = if repo.file_name().is_some_and(|name| name == ".git") {
        repo.parent()
    } else {
        Some(repo)
    };
    dir.or(Some(top)).and_then(Path::file_name).map_or_else(
        || "repo".to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// `N files · src 52 · tests 18`, the folders with the most files first
fn folders(files: &BTreeMap<String, String>) -> String {
    let mut count: BTreeMap<&str, usize> = BTreeMap::new();
    for path in files.keys() {
        let top = path.split_once('/').map_or("(root)", |(top, _)| top);
        *count.entry(top).or_default() += 1;
    }
    let mut count: Vec<(&str, usize)> = count.into_iter().collect();
    count.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let mut line = format!("{} files", files.len());
    for (name, files) in count.into_iter().take(DIRS_MAX) {
        let _ = write!(line, " · {name} {files}");
    }
    line
}
