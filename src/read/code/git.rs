use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use sha2::Digest;

const POLL: Duration = Duration::from_millis(5);

/**
 * Runs git in `dir` and returns its stdout, or fails at `deadline`. `--no-optional-locks` keeps
 * `git status` from refreshing the index file, so a read never writes into the repo. Threads feed
 * stdin and drain both pipes, so a full pipe never stalls git while this one watches the clock
 **/
pub(crate) fn git(
    dir: &Path,
    args: &[&str],
    input: Option<Vec<u8>>,
    deadline: Instant,
) -> Result<Vec<u8>> {
    let mut child = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("run git")?;
    if let (Some(mut stdin), Some(input)) = (child.stdin.take(), input) {
        thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }

    let (out_tx, out_rx) = mpsc::channel();
    if let Some(mut stdout) = child.stdout.take() {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stdout.read_to_end(&mut bytes);
            let _ = out_tx.send(bytes);
        });
    }

    let (err_tx, err_rx) = mpsc::channel();
    if let Some(mut stderr) = child.stderr.take() {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stderr.read_to_end(&mut bytes);
            let _ = err_tx.send(bytes);
        });
    }

    let status = loop {
        if let Some(status) = child.try_wait().context("wait for git")? {
            break status;
        }

        if Instant::now() >= deadline {
            // A child stuck on a stalled mount outlives SIGKILL, so it is reaped off this thread
            let _ = child.kill();
            thread::spawn(move || child.wait());
            bail!("git {} did not finish in time", args.join(" "));
        }

        thread::sleep(POLL);
    };
    let left = deadline.saturating_duration_since(Instant::now());
    let out = out_rx
        .recv_timeout(left)
        .with_context(|| format!("git {} output did not end in time", args.join(" ")))?;
    if !status.success() {
        let err = err_rx.recv_timeout(left).unwrap_or_default();
        bail!(
            "git {} failed ({status}): {}",
            args.join(" "),
            String::from_utf8_lossy(&err).trim()
        );
    }

    Ok(out)
}

/// The worktree root and the repo's common git dir of `dir`, or None outside a work tree
pub(crate) fn discover(dir: &Path, deadline: Instant) -> Option<(PathBuf, PathBuf)> {
    let out = git(
        dir,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
        ],
        None,
        deadline,
    )
    .ok()?;
    let text = String::from_utf8(out).ok()?;
    let mut lines = text.lines();
    let top = PathBuf::from(lines.next()?);
    let common = PathBuf::from(lines.next()?);
    Some((top, common))
}

/// The commit HEAD names, empty in a repo with no commit yet, and the path of the index file
pub(crate) fn head_and_index(top: &Path, deadline: Instant) -> Result<(String, PathBuf)> {
    let out = git(
        top,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        None,
        deadline,
    )?;
    let index = PathBuf::from(String::from_utf8(out)?.trim());
    let head = git(
        top,
        &["rev-parse", "-q", "--verify", "HEAD"],
        None,
        deadline,
    )
    .map(|out| String::from_utf8_lossy(&out).trim().to_string())
    .unwrap_or_default();
    Ok((head, index))
}

/// Regular files in the index at stage 0 as path to blob, so links, submodules and conflicts drop out
pub(crate) fn ls_files(top: &Path, deadline: Instant) -> Result<HashMap<String, String>> {
    let out = git(top, &["ls-files", "-s", "-z"], None, deadline)?;
    let mut files = HashMap::new();
    for entry in out
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let entry = String::from_utf8_lossy(entry);
        let Some((meta, path)) = entry.split_once('\t') else {
            continue;
        };
        let mut meta = meta.split(' ');
        let (Some(mode), Some(oid), Some(stage)) = (meta.next(), meta.next(), meta.next()) else {
            continue;
        };
        if stage == "0" && matches!(mode, "100644" | "100755") {
            files.insert(path.to_string(), oid.to_string());
        }
    }
    Ok(files)
}

/// Paths that differ from the index or HEAD, and untracked files that are not ignored
pub(crate) fn changed(top: &Path, deadline: Instant) -> Result<Vec<String>> {
    let out = git(
        top,
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=all",
        ],
        None,
        deadline,
    )?;
    let mut paths = Vec::new();
    let mut entries = out
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty());
    while let Some(entry) = entries.next() {
        let entry = String::from_utf8_lossy(entry);
        // Fields before the path: 8 for a change, 9 for a rename, 10 for a conflict
        let fields = match entry.as_bytes().first() {
            Some(b'1') => 8,
            Some(b'2') => {
                // The original path of a rename follows as its own entry
                entries.next();
                9
            }
            Some(b'u') => 10,
            Some(b'?') => 1,
            _ => continue,
        };
        if let Some(path) = entry.splitn(fields + 1, ' ').nth(fields) {
            paths.push(path.to_string());
        }
    }
    Ok(paths)
}

/// The paths among `paths` that `.gitattributes` marks `linguist-vendored` or `linguist-generated`
pub(crate) fn vendored(top: &Path, paths: &[&str], deadline: Instant) -> Result<HashSet<String>> {
    if paths.is_empty() {
        return Ok(HashSet::new());
    }

    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(path.as_bytes());
        input.push(0);
    }
    let out = git(
        top,
        &[
            "check-attr",
            "-z",
            "--stdin",
            "linguist-vendored",
            "linguist-generated",
        ],
        Some(input),
        deadline,
    )?;
    let fields: Vec<&[u8]> = out.split(|byte| *byte == 0).collect();
    let mut marked = HashSet::new();
    for triple in fields.as_chunks::<3>().0 {
        if matches!(triple[2], b"set" | b"true") {
            marked.insert(String::from_utf8_lossy(triple[0]).into_owned());
        }
    }
    Ok(marked)
}

/// The branch HEAD is on, or empty when it is detached
pub(crate) fn branch(top: &Path, deadline: Instant) -> String {
    git(
        top,
        &["symbolic-ref", "--short", "-q", "HEAD"],
        None,
        deadline,
    )
    .map(|out| String::from_utf8_lossy(&out).trim().to_string())
    .unwrap_or_default()
}

/// The first of these refs that exists names the default branch
const DEFAULTS: [&str; 4] = ["origin/main", "origin/master", "main", "master"];

/// The files the branch changed against its merge base with the default branch, none on the default branch
pub(crate) fn branch_files(top: &Path, deadline: Instant) -> Vec<String> {
    let remote = git(
        top,
        &["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"],
        None,
        deadline,
    )
    .map(|out| String::from_utf8_lossy(&out).trim().to_string())
    .ok()
    .filter(|name| !name.is_empty());
    let default = remote.or_else(|| {
        DEFAULTS.iter().find_map(|name| {
            git(top, &["rev-parse", "--verify", "-q", name], None, deadline)
                .ok()
                .map(|_| (*name).to_string())
        })
    });
    let Some(default) = default else {
        return Vec::new();
    };
    let Ok(base) = git(top, &["merge-base", "HEAD", &default], None, deadline) else {
        return Vec::new();
    };
    let base = String::from_utf8_lossy(&base).trim().to_string();
    git(
        top,
        &["diff", "--name-only", "--no-renames", "-z", &base, "HEAD"],
        None,
        deadline,
    )
    .map(|out| paths(&out))
    .unwrap_or_default()
}

/// The files the last commits touched, newest first
pub(crate) fn recent_files(top: &Path, deadline: Instant) -> Vec<String> {
    git(
        top,
        &[
            "log",
            "-n",
            "5",
            "--name-only",
            "--no-renames",
            "-z",
            "--pretty=format:",
        ],
        None,
        deadline,
    )
    .map(|out| paths(&out))
    .unwrap_or_default()
}

/// The unique paths of a NUL separated list, in order
fn paths(out: &[u8]) -> Vec<String> {
    let mut seen = HashSet::new();
    out.split(|byte| *byte == 0)
        .map(|path| String::from_utf8_lossy(path).trim_matches('\n').to_string())
        .filter(|path| !path.is_empty() && seen.insert(path.clone()))
        .collect()
}

/// The size of blobs by oid through one `git cat-file --batch-check`, which reads no content
pub(crate) fn sizes(
    top: &Path,
    oids: &[&str],
    deadline: Instant,
) -> Result<HashMap<String, usize>> {
    if oids.is_empty() {
        return Ok(HashMap::new());
    }

    let mut input = Vec::new();
    for oid in oids {
        input.extend_from_slice(oid.as_bytes());
        input.push(b'\n');
    }
    let out = git(top, &["cat-file", "--batch-check"], Some(input), deadline)?;
    let mut sizes = HashMap::new();
    for line in String::from_utf8_lossy(&out).lines() {
        let mut parts = line.split(' ');
        // "<oid> missing" has two fields
        let (Some(oid), Some("blob"), Some(size)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        sizes.insert(oid.to_string(), size.parse().context("cat-file size")?);
    }
    Ok(sizes)
}

/// The contents of blobs by oid through one `git cat-file --batch`. A missing blob is left out
pub(crate) fn cat_blobs(
    top: &Path,
    oids: &[&str],
    deadline: Instant,
) -> Result<HashMap<String, Vec<u8>>> {
    if oids.is_empty() {
        return Ok(HashMap::new());
    }

    let mut input = Vec::new();
    for oid in oids {
        input.extend_from_slice(oid.as_bytes());
        input.push(b'\n');
    }
    let out = git(top, &["cat-file", "--batch"], Some(input), deadline)?;
    let mut blobs = HashMap::new();
    let mut rest = out.as_slice();
    while let Some(end) = rest.iter().position(|byte| *byte == b'\n') {
        let header = String::from_utf8_lossy(&rest[..end]).into_owned();
        rest = &rest[end + 1..];
        let mut parts = header.split(' ');
        let (Some(oid), Some(kind), Some(size)) = (parts.next(), parts.next(), parts.next()) else {
            // "<oid> missing" has two fields and no content
            continue;
        };
        let size: usize = size.parse().context("cat-file size")?;
        if rest.len() < size + 1 {
            bail!("cat-file output ends inside {oid}");
        }

        if kind == "blob" {
            blobs.insert(oid.to_string(), rest[..size].to_vec());
        }

        rest = &rest[size + 1..];
    }
    Ok(blobs)
}

/// The hash a repo names its objects with
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObjectFormat {
    Sha1,
    Sha256,
}

/// The git blob oid of `content`, the same as `git hash-object --no-filters`, without a process
pub(crate) fn blob_oid(content: &[u8], format: ObjectFormat) -> String {
    let header = format!("blob {}\0", content.len());
    match format {
        ObjectFormat::Sha256 => {
            let mut hasher = sha2::Sha256::new();
            hasher.update(header.as_bytes());
            hasher.update(content);
            hasher
                .finalize()
                .iter()
                .fold(String::new(), |mut hex, byte| {
                    let _ = write!(hex, "{byte:02x}");
                    hex
                })
        }
        ObjectFormat::Sha1 => {
            let mut hasher = sha1_smol::Sha1::new();
            hasher.update(header.as_bytes());
            hasher.update(content);
            hasher.digest().to_string()
        }
    }
}
