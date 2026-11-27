//! The repo a session belongs to, read from the directory the agent ran in

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

/// The first records of a transcript carry its `cwd`, so a few lines are enough
const CWD_LINES: usize = 50;

/// A task branch is named `gh-task-12-...`, `task-12-...` or `gh-issue-12-...`. A repo slot holding
/// one is a worktree nested inside another worktree and names no repo
static BRANCH_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:gh-)?(?:task|issue)-\d+-").expect("branch name regex"));

/// The repo a working directory under `home` belongs to, `None` for scratch work. A worktree
/// resolves to its repo, so every session for `webapp` lands under `webapp` whichever checkout it ran in
pub fn repo_for_path(path: &Path, home: &Path) -> Option<String> {
    if scratch(path, home) {
        return None;
    }

    resolve(path, home)
}

/// A Claude project folder is skipped by its name, which is its `cwd` written with dashes
pub(crate) fn should_skip(encoded: &str) -> bool {
    ["-", "-tmp", "-private-tmp", "-var-tmp"].contains(&encoded)
        || encoded.contains("--claude-jobs-")
        || encoded.contains("--cache-")
        || encoded.starts_with("-tmp-")
        || encoded.starts_with("-private-tmp-")
        || encoded.starts_with("-private-var-folders-")
        || encoded.starts_with("-var-folders-")
        || encoded.starts_with("-var-tmp-")
        || encoded.contains("-T--tmp")
}

fn resolve(path: &Path, home: &Path) -> Option<String> {
    let parts: Vec<&str> = path
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect();
    // A Claude worktree lives inside its repo, so the repo is the folder that holds `.claude`
    if let Some(at) = parts
        .windows(2)
        .position(|pair| pair == [".claude", "worktrees"])
    {
        return at.checked_sub(1).and_then(|before| slot(parts[before]));
    }

    // A worktree folder holds `<repo>/<branch>`, whatever tool made it
    if let Some(at) = parts
        .iter()
        .position(|part| *part == "worktrees" || *part == ".worktrees")
    {
        return parts.get(at + 1).and_then(|name| slot(name));
    }

    git_repo(path).or_else(|| folder_project(path, &parts, home))
}

/// A folder outside git is a project of its own, unless it is the home, sits in a hidden folder
/// of the home such as a tool's state, or holds repos, as a projects folder does
fn folder_project(path: &Path, parts: &[&str], home: &Path) -> Option<String> {
    let hidden = path.strip_prefix(home).is_ok_and(|rel| {
        rel.components()
            .any(|part| part.as_os_str().to_string_lossy().starts_with('.'))
    });
    if path == home || hidden || holds_repos(path) {
        return None;
    }

    slot(parts.last()?)
}

fn holds_repos(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.path().join(".git").exists())
    })
}

/// The repo of a Claude project folder, from the `cwd` its transcripts record. A folder whose
/// transcripts are gone falls back to its name
pub(crate) fn repo_of_project(dir: &Path, home: &Path) -> Option<String> {
    let name = dir.file_name()?.to_str()?;
    if should_skip(name) {
        return None;
    }

    let cwd = recorded_cwd(dir).unwrap_or_else(|| decode(name, home));
    resolve(&cwd, home)
}

/**
 * Claude names a project folder after its `cwd` with every character but a letter or a digit
 * written as `-`. Below the home each step takes the longest folder on disk whose name writes the
 * same, so a dash inside a name survives. A name from outside the home is only split at its
 * dashes, since a stat there can wait on an automounted `/home`
 **/
fn decode(name: &str, home: &Path) -> PathBuf {
    let Some(rest) = name.strip_prefix(&encode(&home.to_string_lossy())) else {
        return PathBuf::from(name.replace('-', "/"));
    };

    let mut path = home.to_path_buf();
    let mut rest = rest.strip_prefix('-').unwrap_or(rest);
    while let Some((child, used)) = next_folder(&path, rest) {
        path.push(child);
        rest = rest.get(used + 1..).unwrap_or("");
    }
    path.join(rest.replace('-', "/"))
}

/// The longest folder in `dir` whose name writes as the start of `rest`, with the length it takes.
/// A folder brain may not list, as in a sandbox, is probed with a leading dash read as a dot
fn next_folder(dir: &Path, rest: &str) -> Option<(String, usize)> {
    if rest.is_empty() {
        return None;
    }

    let fits = |written: &str| rest == written || rest.starts_with(&format!("{written}-"));
    if let Ok(entries) = fs::read_dir(dir) {
        return entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|child| fits(&encode(child)))
            .max_by_key(String::len)
            .map(|child| {
                let used = encode(&child).len();
                (child, used)
            });
    }

    let ends: Vec<usize> = rest
        .match_indices('-')
        .map(|(at, _)| at)
        .chain([rest.len()])
        .filter(|end| *end > 0)
        .collect();
    ends.into_iter().rev().find_map(|end| {
        let written = &rest[..end];
        let name = written
            .strip_prefix('-')
            .map_or_else(|| written.to_string(), |hidden| format!(".{hidden}"));
        dir.join(&name).is_dir().then_some((name, end))
    })
}

fn encode(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// The repo of one transcript, from its own `cwd`, else from its project folder
pub(crate) fn repo_of_transcript(file: &Path, home: &Path) -> Option<String> {
    let dir = file.parent()?;
    if should_skip(dir.file_name()?.to_str()?) {
        return None;
    }

    match cwd_in(file) {
        Some(cwd) => resolve(&cwd, home),
        None => repo_of_project(dir, home),
    }
}

fn recorded_cwd(dir: &Path) -> Option<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(OsStr::to_str) == Some("jsonl"))
        .collect();
    files.sort();
    files.iter().find_map(|file| cwd_in(file))
}

fn cwd_in(file: &Path) -> Option<PathBuf> {
    let reader = BufReader::new(File::open(file).ok()?);
    reader
        .lines()
        .take(CWD_LINES)
        .map_while(Result::ok)
        .filter(|line| line.contains("\"cwd\""))
        .find_map(|line| {
            let record: Value = serde_json::from_str(&line).ok()?;
            let cwd = record.get("cwd")?.as_str()?;
            (!cwd.is_empty()).then(|| PathBuf::from(cwd))
        })
}

fn slot(name: &str) -> Option<String> {
    (!name.starts_with('.') && !BRANCH_NAME.is_match(name)).then(|| name.to_string())
}

/// The repo that holds the nearest folder still on disk, named by its main checkout, so a removed
/// subfolder still maps to its repo
fn git_repo(path: &Path) -> Option<String> {
    let dir = path.ancestors().find(|dir| dir.is_dir())?;
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }

    let common = PathBuf::from(String::from_utf8(out.stdout).ok()?.trim());
    let repo = if common.file_name() == Some(OsStr::new(".git")) {
        common.parent()?
    } else {
        &common
    };
    slot(repo.file_name()?.to_str()?)
}

/// A temp folder outside the home, or a tool's jobs or cache folder anywhere
fn scratch(path: &Path, home: &Path) -> bool {
    let text = path.to_string_lossy();
    if text.contains("/.claude/jobs/") || text.contains("/.cache/") {
        return true;
    }

    !path.starts_with(home)
        && (text.is_empty()
            || text == "/"
            || [
                "/tmp",
                "/private/tmp",
                "/var/tmp",
                "/var/folders",
                "/private/var/folders",
            ]
            .iter()
            .any(|tmp| path.starts_with(tmp)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn a_worktree_folder_names_its_repo_wherever_it_lives() {
        for (path, repo) in [
            ("/home/alice/.worktrees/webapp/feat-x", Some("webapp")),
            (
                "/home/alice/.worktrees/webapp/feat-x/src/deep",
                Some("webapp"),
            ),
            ("/home/alice/.grok/worktrees/shop/gh-issue-1", Some("shop")),
            ("/home/alice/.tool/worktrees/infra/run-12", Some("infra")),
            ("/srv/worktrees/tools-shared/main", Some("tools-shared")),
            (
                "/home/alice/Projects/webapp/.claude/worktrees/fix",
                Some("webapp"),
            ),
            ("/home/alice/.worktrees/gh-task-12-nested", None),
            ("/home/alice/.worktrees", None),
            ("/tmp/scratch/.worktrees/webapp/x", None),
            ("/home/alice/.claude/jobs/ab12/tmp", None),
            ("/home/alice/.cache/tool-sandbox/worktrees/main", None),
        ] {
            assert_eq!(
                repo_for_path(Path::new(path), Path::new("/home/alice")).as_deref(),
                repo,
                "{path}"
            );
        }
    }

    #[test]
    fn a_checkout_on_disk_names_its_repo_through_git_and_a_removed_subfolder_still_maps() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("Projects/webapp");
        fs::create_dir_all(repo.join("src")).unwrap();
        git(&repo, &["init", "-q"]);
        assert_eq!(
            resolve(&repo.join("src"), dir.path()).as_deref(),
            Some("webapp")
        );
        assert_eq!(
            resolve(&repo.join("gone/deeper"), dir.path()).as_deref(),
            Some("webapp")
        );
        // Outside git the folder names itself, but not the home, a hidden folder or a folder of repos
        let home = dir.path();
        assert_eq!(
            resolve(&home.join("Projects/notes"), home).as_deref(),
            Some("notes")
        );
        assert_eq!(resolve(home, home), None);
        assert_eq!(resolve(&home.join("Projects"), home), None);
        assert_eq!(resolve(&home.join(".tool/state/41701"), home), None);
    }

    #[test]
    fn a_project_folder_maps_by_the_cwd_its_transcripts_record_else_by_its_name() {
        let dir = tempfile::tempdir().unwrap();
        // The name says one repo and the transcript another, the transcript wins
        let project = dir.path().join("-home-alice--worktrees-other-x");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("a.jsonl"),
            "{\"type\":\"summary\"}\n{\"type\":\"user\",\"cwd\":\"/home/alice/.worktrees/tools-shared/feat-x\"}\n",
        )
        .unwrap();
        assert_eq!(
            repo_of_project(&project, dir.path()).as_deref(),
            Some("tools-shared")
        );
        assert_eq!(
            repo_of_transcript(&project.join("a.jsonl"), dir.path()).as_deref(),
            Some("tools-shared")
        );

        // A dash inside a folder name survives when the folder is on disk
        fs::create_dir_all(dir.path().join("Projects/tools-shared/src")).unwrap();
        let written = encode(&dir.path().to_string_lossy());
        assert_eq!(
            decode(&format!("{written}-Projects-tools-shared-src"), dir.path()),
            dir.path().join("Projects/tools-shared/src")
        );
        assert_eq!(
            decode(
                &format!("{written}-Projects-tools-shared-gone-x"),
                dir.path()
            ),
            dir.path().join("Projects/tools-shared/gone/x")
        );

        let only_memory = dir.path().join("-home-alice--worktrees-webapp-feat-x");
        fs::create_dir_all(only_memory.join("memory")).unwrap();
        assert_eq!(
            repo_of_project(&only_memory, dir.path()).as_deref(),
            Some("webapp")
        );
        assert_eq!(
            repo_of_project(&dir.path().join("-private-tmp-x"), dir.path()),
            None
        );
    }

    #[test]
    fn skips_tmp_jobs_and_unmapped_dirs() {
        assert!(should_skip("-private-tmp-scratch"));
        assert!(should_skip("-tmp-foo"));
        assert!(should_skip("-private-tmp-scratch-repo"));
        assert!(should_skip("-private-var-folders-83-abc-T--tmpinfFr9"));
        assert!(should_skip("-home-alice--claude-jobs-abc-tmp-repo"));
        assert!(should_skip("-"));
        assert!(!should_skip("-home-alice-Projects-webapp"));
        assert!(!should_skip(
            "-home-alice--grok-worktrees-webapp-gh-issue-1"
        ));
        assert!(!should_skip("-home-alice--worktrees-webapp-feat-x"));
        assert!(should_skip("-Users-gb--cache-tool-sandbox-probe"));
        assert!(should_skip("-private-tmp"));
    }
}
