use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use std::{fs, thread};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::clock;
use crate::vault::session::with_token;

pub const SETTLE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct Options {
    pub dir: PathBuf,
    /// Wait between the two looks at a file size
    pub settle: Duration,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub sent: usize,
    /// Same content as a file sent before, moved without an upload
    pub duplicate: usize,
    /// Still being written, left for the next run
    pub waiting: usize,
    pub failed: usize,
}

#[derive(Deserialize)]
struct Stored {
    name: String,
}

pub fn default_dir(home: &Path) -> PathBuf {
    home.join("Brain/Inbox")
}

/// Upload every settled file in the folder to `POST /api/inbox`, then move it to `sent/<date>/`
pub fn push(base: &str, token: &str, opts: &Options) -> Result<Stats> {
    let mut stats = Stats::default();
    if !opts.dir.is_dir() {
        return Ok(stats);
    }
    let first = snapshot(&opts.dir)?;
    if first.is_empty() {
        return Ok(stats);
    }
    thread::sleep(opts.settle);
    let sent_dir = opts.dir.join("sent");
    let ledger = sent_dir.join(".hashes");
    let mut seen = read_ledger(&ledger);
    let day = &clock::now_utc()[..10];

    for (path, before) in first {
        if snapshot_one(&path) != Some(before) {
            stats.waiting += 1;
            continue;
        }
        match send_one(base, token, &path, &mut seen, &ledger) {
            Ok(true) => stats.sent += 1,
            Ok(false) => stats.duplicate += 1,
            Err(err) => {
                eprintln!("inbox {}: {err:#}", path.display());
                stats.failed += 1;
                continue;
            }
        }
        if let Err(err) = move_to_sent(&path, &sent_dir.join(day)) {
            eprintln!("inbox {}: {err:#}", path.display());
            stats.failed += 1;
        }
    }
    Ok(stats)
}

type Look = (u64, SystemTime);

fn snapshot(dir: &Path) -> Result<Vec<(PathBuf, Look)>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let path = entry?.path();
        let hidden = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(|name| name.starts_with('.'));
        if hidden {
            continue;
        }
        if let Some(look) = snapshot_one(&path) {
            files.push((path, look));
        }
    }
    files.sort();
    Ok(files)
}

fn snapshot_one(path: &Path) -> Option<Look> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some((meta.len(), meta.modified().ok()?))
}

/// True when the file was uploaded, false when its content went up before
fn send_one(
    base: &str,
    token: &str,
    path: &Path,
    seen: &mut HashSet<String>,
    ledger: &Path,
) -> Result<bool> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let hash = format!("{:x}", Sha256::digest(&bytes));
    if seen.contains(&hash) {
        return Ok(false);
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("file name is not utf-8")?;
    upload(base, token, name, bytes)?;
    seen.insert(hash.clone());
    if let Some(parent) = ledger.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(ledger)
        .with_context(|| format!("open {}", ledger.display()))?;
    writeln!(file, "{hash}")?;
    Ok(true)
}

fn read_ledger(path: &Path) -> HashSet<String> {
    fs::read_to_string(path)
        .map(|text| text.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

fn upload(base: &str, token: &str, name: &str, bytes: Vec<u8>) -> Result<String> {
    let url = format!("{}/api/inbox", base.trim_end_matches('/'));
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(600)))
        .build()
        .into();
    let mut response = with_token(agent.post(&url), token)
        .header("content-type", "application/octet-stream")
        .header("x-filename", &percent_encode(name))
        .send(bytes)
        .context("brain server request")?;
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .read_to_string()
        .context("read brain server response")?;
    if status != 200 {
        bail!("brain server returned {status}: {body}");
    }
    Ok(serde_json::from_str::<Stored>(&body)?.name)
}

fn percent_encode(name: &str) -> String {
    let mut out = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn move_to_sent(path: &Path, dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let name = path.file_name().context("file name")?;
    let mut dest = dir.join(name);
    let mut n = 2;
    while dest.exists() {
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_default();
        dest = dir.join(format!("{stem}-{n}{ext}"));
        n += 1;
    }
    fs::rename(path, &dest).with_context(|| format!("move {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_names_the_server_decodes() {
        assert_eq!(percent_encode("a b é.pdf"), "a%20b%20%C3%A9.pdf");
    }

    #[test]
    fn moving_twice_keeps_both_files() {
        let dir = tempfile::tempdir().unwrap();
        let sent = dir.path().join("sent");
        for body in ["one", "two"] {
            let file = dir.path().join("a.txt");
            fs::write(&file, body).unwrap();
            move_to_sent(&file, &sent).unwrap();
        }
        assert_eq!(fs::read_to_string(sent.join("a.txt")).unwrap(), "one");
        assert_eq!(fs::read_to_string(sent.join("a-2.txt")).unwrap(), "two");
    }
}
