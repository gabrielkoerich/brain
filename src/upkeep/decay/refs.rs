use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind::{self, InvalidData, NotFound};
use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError, mpsc};
use std::time::{Duration, Instant};
use std::{mem, thread};

use super::{Fact, Scan, score_exempt};

impl Scan {
    fn over(&self) -> bool {
        Instant::now() >= self.deadline || self.stop.load(Ordering::SeqCst)
    }

    /// Logs the cause on stderr and keeps it for the report and `/health`
    fn leave_unjudged(&self, project: &str, cause: &str) {
        eprintln!("decay: {project}: {cause}");
        self.unjudged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("{project}: {cause}"));
    }

    pub(super) fn take_unjudged(&self) -> Vec<String> {
        let mut unjudged =
            mem::take(&mut *self.unjudged.lock().unwrap_or_else(PoisonError::into_inner));
        unjudged.sort();
        unjudged
    }
}

/// A repo whose search or path checks did not finish, or failed, has its references left unjudged
pub(super) fn broken_refs(
    facts: &[Fact],
    repos: Option<&Path>,
    scan: &Scan,
    exempt: &[String],
) -> HashMap<String, Vec<String>> {
    let Some(repos) = repos else {
        return HashMap::new();
    };
    let mut by_project: HashMap<String, (Vec<String>, Vec<String>)> = HashMap::new();
    let mut wanted: HashMap<String, (Vec<String>, Vec<String>)> = HashMap::new();
    for fact in facts {
        if fact.file.is_none() || fact.pinned || fact.always || score_exempt(fact, exempt) {
            continue;
        }
        if !matches!(fact.status.as_str(), "active" | "stale") {
            continue;
        }
        let Some(project) = fact.project.as_deref() else {
            continue;
        };
        if project.is_empty() || project.contains('/') || project.contains("..") {
            continue;
        }
        let (paths, texts) = split_refs(&fact.text);
        if paths.is_empty() && texts.is_empty() {
            continue;
        }
        let entry = by_project.entry(project.to_string()).or_default();
        entry.0.extend(paths.iter().cloned());
        entry.1.extend(texts.iter().cloned());
        wanted.insert(fact.id.clone(), (paths, texts));
    }
    let mut found: HashMap<String, (HashSet<String>, HashSet<String>)> = HashMap::new();
    for (project, (paths, texts)) in &by_project {
        let repo = repos.join(project);
        let missing_paths = match missing_paths(&repo, paths, scan) {
            Some(Paths::Missing(missing)) => missing,
            Some(Paths::NoRepo) => continue,
            None => {
                scan.leave_unjudged(project, "the path checks failed or ran out of time");
                continue;
            }
        };
        let mut unique: Vec<String> = texts
            .iter()
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        unique.sort();
        match present_text(&repo, &unique, scan) {
            Ok(present) => {
                found.insert(project.clone(), (missing_paths, present));
            }
            Err(Stop::Late) => scan.leave_unjudged(project, "the search ran out of time"),
            Err(Stop::Unreadable) => scan.leave_unjudged(project, "could not read a file"),
        }
    }
    let mut out = HashMap::new();
    for fact in facts {
        let Some((paths, texts)) = wanted.get(&fact.id) else {
            continue;
        };
        let Some((missing_paths, present)) = fact.project.as_deref().and_then(|p| found.get(p))
        else {
            continue;
        };
        let mut missing: Vec<String> = paths
            .iter()
            .filter(|path| missing_paths.contains(*path))
            .cloned()
            .collect();
        missing.extend(
            texts
                .iter()
                .filter(|text| !present.contains(*text))
                .cloned(),
        );
        if !missing.is_empty() {
            missing.sort();
            missing.dedup();
            out.insert(fact.id.clone(), missing);
        }
    }
    out
}

enum Paths {
    NoRepo,
    Missing(HashSet<String>),
}

/**
 * A `stat` on a hard mount that stalled never returns, and one on a soft mount fails with EIO, so
 * the checks run on a detached thread under the scan's deadline, and only "not found" counts as
 * missing. `None` when a check failed or the deadline passed first
 **/
fn missing_paths(repo: &Path, paths: &[String], scan: &Scan) -> Option<Paths> {
    let (tx, rx) = mpsc::channel();
    let (repo, paths, stat) = (repo.to_path_buf(), paths.to_vec(), scan.stat);
    thread::spawn(move || {
        let _ = tx.send(check_paths(&repo, &paths, stat));
    });
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) if !scan.over() => {}
            Err(_) => return None,
        }
    }
}

fn check_paths(
    repo: &Path,
    paths: &[String],
    stat: fn(&Path) -> io::Result<fs::Metadata>,
) -> Option<Paths> {
    match stat(repo) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Some(Paths::NoRepo),
        Err(err) if err.kind() == ErrorKind::NotFound => return Some(Paths::NoRepo),
        Err(_) => return None,
    }
    let mut missing = HashSet::new();
    for token in paths {
        if token
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        {
            missing.insert(token.clone());
            continue;
        }

        match stat(&repo.join(token)) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => {
                missing.insert(token.clone());
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                missing.insert(token.clone());
            }
            Err(_) => return None,
        }
    }
    Some(Paths::Missing(missing))
}

fn split_refs(text: &str) -> (Vec<String>, Vec<String>) {
    let mut paths = Vec::new();
    let mut texts = Vec::new();
    for span in code_spans(text) {
        if !is_ref(span) {
            continue;
        }
        if is_path_token(span) {
            paths.push(span.to_string());
        } else {
            texts.push(span.to_string());
        }
    }
    paths.sort();
    paths.dedup();
    texts.sort();
    texts.dedup();
    paths.truncate(32);
    texts.truncate(32);
    (paths, texts)
}

fn code_spans(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find('`') {
        rest = &rest[start + 1..];
        if rest.starts_with('`') {
            let n = rest.chars().take_while(|c| *c == '`').count();
            rest = &rest[n..];
            continue;
        }
        let Some(end) = rest.find('`') else {
            break;
        };
        let span = &rest[..end];
        rest = &rest[end + 1..];
        if !span.is_empty() && !span.chars().any(char::is_whitespace) {
            out.push(span);
        }
    }
    out
}

fn is_ref(span: &str) -> bool {
    if span.len() < 3 || span.len() > 200 || span.contains("://") {
        return false;
    }
    if (span.starts_with("--") || (span.starts_with('-') && span.len() >= 4))
        && span[1..]
            .trim_start_matches('-')
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
        && span.chars().any(|c| c.is_ascii_alphabetic())
    {
        return true;
    }
    if span.contains("::") {
        return span
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == ':' || c == '_');
    }
    if is_path_token(span) {
        return span
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '.' | '-'));
    }
    span.contains('_')
        && span
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && span.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_path_token(span: &str) -> bool {
    if span.contains('/') {
        return true;
    }
    match span.rsplit_once('.') {
        Some((name, ext)) if !name.is_empty() => is_ext(ext),
        _ => false,
    }
}

fn is_ext(ext: &str) -> bool {
    matches!(
        ext,
        "rs" | "md"
            | "py"
            | "toml"
            | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "go"
            | "yml"
            | "yaml"
            | "sql"
            | "json"
            | "sh"
            | "txt"
    )
}

/// Why a search judged nothing
#[derive(Debug)]
pub(super) enum Stop {
    Late,
    Unreadable,
}

/// The needles found in `repo`, or why the search judged nothing
pub(super) fn present_text(
    repo: &Path,
    needles: &[String],
    scan: &Scan,
) -> Result<HashSet<String>, Stop> {
    if needles.is_empty() {
        return Ok(HashSet::new());
    }
    match rg_present(repo, needles, scan) {
        Search::Done(found) => Ok(found),
        Search::Unavailable => walk_present(repo, needles, scan),
        Search::Late => Err(Stop::Late),
        Search::Unreadable => Err(Stop::Unreadable),
    }
}

pub(super) enum Search {
    Done(HashSet<String>),
    /// No usable rg, so the slow walk runs
    Unavailable,
    Late,
    /// rg exited 2, on any file it could not read
    Unreadable,
}

pub(super) fn rg_present(repo: &Path, needles: &[String], scan: &Scan) -> Search {
    let mut found = HashSet::new();
    for chunk in needles.chunks(40) {
        let mut cmd = Command::new(&scan.program);
        cmd.arg("-F")
            .arg("-o")
            .arg("-I")
            .arg("--no-heading")
            .arg("-g")
            .arg("!.git/**");
        for needle in chunk {
            cmd.arg("-e").arg(needle);
        }
        cmd.arg(repo)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let Ok(mut child) = cmd.spawn() else {
            return Search::Unavailable;
        };
        let Some(mut stdout) = child.stdout.take() else {
            return Search::Unavailable;
        };
        // A reader thread keeps a full pipe from stalling rg while this one watches the clock
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stdout.read_to_end(&mut bytes);
            let _ = tx.send(bytes);
        });
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if scan.over() => {
                    let reap = scan.reap;
                    thread::spawn(move || reap(child));
                    return Search::Late;
                }
                Ok(None) => thread::sleep(Duration::from_millis(20)),
                Err(_) => return Search::Unavailable,
            }
        };
        // Exit 2 is any unreadable file, EIO included, so the search judged nothing
        if status.code() == Some(2) {
            return Search::Unreadable;
        }
        if !matches!(status.code(), Some(0 | 1)) {
            return Search::Late;
        }
        let left = scan.deadline.saturating_duration_since(Instant::now());
        let Ok(bytes) = rx.recv_timeout(left) else {
            return Search::Late;
        };
        for line in String::from_utf8_lossy(&bytes).lines() {
            found.insert(line.to_string());
        }
    }
    Search::Done(found)
}

/// A child in uninterruptible wait on a stalled mount outlives SIGKILL, so this runs off the caller
pub(super) fn reap(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/**
 * The slow search for a host with no rg. It runs on a detached thread under the scan's deadline,
 * since a read on a hard mount never returns. Only "not found" and a non UTF-8 file are skipped,
 * any other error leaves the search unjudged
 **/
pub(super) fn walk_present(
    repo: &Path,
    needles: &[String],
    scan: &Scan,
) -> Result<HashSet<String>, Stop> {
    let (tx, rx) = mpsc::channel();
    let (repo, needles) = (repo.to_path_buf(), needles.to_vec());
    let (list, stop, deadline) = (scan.list, Arc::clone(&scan.stop), scan.deadline);
    thread::spawn(move || {
        let _ = tx.send(walk_files(&repo, &needles, list, &|| {
            Instant::now() >= deadline || stop.load(Ordering::SeqCst)
        }));
    });
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) if !scan.over() => {}
            Err(_) => return Err(Stop::Late),
        }
    }
}

fn walk_files(
    repo: &Path,
    needles: &[String],
    list: fn(&Path) -> io::Result<fs::ReadDir>,
    over: &dyn Fn() -> bool,
) -> Result<HashSet<String>, Stop> {
    let mut found = HashSet::new();
    let mut pending = vec![repo.to_path_buf()];
    while let Some(dir) = pending.pop() {
        if over() {
            return Err(Stop::Late);
        }

        if found.len() == needles.len() {
            break;
        }
        let entries = match list(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == NotFound => continue,
            Err(_) => return Err(Stop::Unreadable),
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return Err(Stop::Unreadable);
            };
            let Ok(kind) = entry.file_type() else {
                return Err(Stop::Unreadable);
            };
            if kind.is_symlink() {
                continue;
            }
            let path = entry.path();
            if kind.is_dir() {
                if entry.file_name() != ".git" {
                    pending.push(path);
                }
                continue;
            }
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(err) if err.kind() == NotFound => continue,
                Err(_) => return Err(Stop::Unreadable),
            };
            if meta.len() > 2_000_000 {
                continue;
            }
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(err) if matches!(err.kind(), NotFound | InvalidData) => continue,
                Err(_) => return Err(Stop::Unreadable),
            };
            for needle in needles {
                if !found.contains(needle) && text.contains(needle) {
                    found.insert(needle.clone());
                }
            }
        }
    }
    Ok(found)
}
