use std::cmp::Reverse;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use std::{env, result};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::store::db::Writer;
use crate::store::sqlite::Db;
use crate::text::fsio::atomic_write;
use crate::text::redact;
use crate::vault::write::memory_note;

pub const CHECKPOINT_SOURCE: &str = "claude-memory";
/// Folders that hold `<repo>/<branch>` checkouts, separated as in `PATH`. `~/` names the home
pub const WORKTREE_ROOTS_ENV: &str = "BRAIN_WORKTREE_ROOTS";
/// Folders that hold `<repo>` checkouts, separated as in `PATH`. `~/` names the home
pub const REPO_ROOTS_ENV: &str = "BRAIN_REPO_ROOTS";
/// Each relative to the home, for a machine that sets neither variable
const DEFAULT_WORKTREE_ROOTS: [&str; 2] = [".worktrees", ".grok/worktrees"];
const DEFAULT_REPO_ROOTS: [&str; 1] = ["Projects"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub written: usize,
    pub skipped: usize,
    pub ignored: usize,
}

pub fn default_home() -> Result<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}

/// The folders checkouts live in. Read from the environment, since a client that saves sessions
/// has no config file
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roots {
    pub worktrees: Vec<Root>,
    pub repos: Vec<Root>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    pub path: PathBuf,
    /// How Claude's name for a session folder spells this root
    marker: String,
}

impl Roots {
    pub fn from_env(home: &Path) -> Self {
        Self::parse(
            home,
            env::var_os(WORKTREE_ROOTS_ENV).as_deref(),
            env::var_os(REPO_ROOTS_ENV).as_deref(),
        )
    }

    /// The defaults, whatever the environment says
    pub fn defaults(home: &Path) -> Self {
        Self::parse(home, None, None)
    }

    pub(crate) fn parse(home: &Path, worktrees: Option<&OsStr>, repos: Option<&OsStr>) -> Self {
        let list = |value: Option<&OsStr>, defaults: &[&str]| -> Vec<Root> {
            let paths: Vec<PathBuf> = match value.filter(|value| !value.is_empty()) {
                Some(value) => env::split_paths(value)
                    .filter(|path| !path.as_os_str().is_empty())
                    .map(|path| match path.strip_prefix("~") {
                        Ok(rest) => home.join(rest),
                        Err(_) => path,
                    })
                    .collect(),
                None => defaults.iter().map(|rel| home.join(rel)).collect(),
            };
            let mut roots: Vec<Root> = paths
                .into_iter()
                .map(|path| Root {
                    marker: marker(home, &path),
                    path,
                })
                .collect();
            // A longer spelling first, so `--grok-worktrees-` is never read as `--worktrees-`
            roots.sort_by_key(|root| Reverse(root.marker.len()));
            roots
        };
        Self {
            worktrees: list(worktrees, &DEFAULT_WORKTREE_ROOTS),
            repos: list(repos, &DEFAULT_REPO_ROOTS),
        }
    }
}

/// A root under the home is matched by its part below the home, so a session folder from another
/// machine with another home still maps
fn marker(home: &Path, root: &Path) -> String {
    match root.strip_prefix(home) {
        Ok(rel) => format!("-{}-", encode_segment(&rel.to_string_lossy())),
        Err(_) => format!("{}-", encode_segment(&root.to_string_lossy())),
    }
}

pub fn default_claude_projects(home: &Path) -> PathBuf {
    home.join(".claude/projects")
}

pub fn claude_memory(config: &Config, claude_projects: &Path, home: &Path) -> Result<Stats> {
    let writer = Writer::open(config)?;
    import_claude_memory(config, claude_projects, home, &writer)
}

pub fn import_claude_memory(
    config: &Config,
    claude_projects: &Path,
    home: &Path,
    writer: &Writer,
) -> Result<Stats> {
    if !claude_projects.exists() {
        bail!(
            "claude projects path is missing: {}",
            claude_projects.display()
        );
    }

    let roots = Roots::from_env(home);
    let repos = known_repos(&roots);
    let mut dirs: Vec<PathBuf> = fs::read_dir(claude_projects)
        .with_context(|| format!("read {}", claude_projects.display()))?
        .filter_map(result::Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|ft| ft.is_dir()))
        .map(|entry| entry.path())
        .collect();
    dirs.sort();

    let mut stats = Stats::default();
    for dir in dirs {
        let encoded = match dir.file_name().and_then(|n| n.to_str()) {
            Some(name) if !name.starts_with('.') => name.to_string(),
            _ => continue,
        };
        let Some(repo) = repo_for(&encoded, &roots, &repos) else {
            stats.ignored += count_md(&dir.join("memory"));
            continue;
        };
        import_project_dir(&dir, &encoded, &repo, &config.vault, writer, &mut stats)?;
    }
    Ok(stats)
}

fn import_project_dir(
    dir: &Path,
    encoded: &str,
    repo: &str,
    vault: &Path,
    writer: &Writer,
    stats: &mut Stats,
) -> Result<()> {
    let memory = dir.join("memory");
    if !memory.is_dir() {
        return Ok(());
    }

    let mut files: Vec<PathBuf> = fs::read_dir(&memory)
        .with_context(|| format!("read {}", memory.display()))?
        .filter_map(result::Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().and_then(|e| e.to_str()) == Some("md")
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.'))
        })
        .collect();
    files.sort();

    for file in files {
        import_file(&file, encoded, repo, vault, writer, stats)?;
    }
    Ok(())
}

fn import_file(
    file: &Path,
    encoded: &str,
    repo: &str,
    vault: &Path,
    writer: &Writer,
    stats: &mut Stats,
) -> Result<()> {
    let name = file
        .file_name()
        .and_then(|n| n.to_str())
        .context("memory file name")?;
    let bytes = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("read {}", file.display())),
    };
    let hash = sha256_hex(&bytes);
    let Ok(text) = String::from_utf8(bytes) else {
        eprintln!("skip {}: not utf-8", file.display());
        stats.ignored += 1;
        return Ok(());
    };

    let external_id = format!("{encoded}/{name}");
    let note = memory_note(encoded, name, repo, &text);
    let dest = vault.join(&note.rel);
    if writer
        .get_checkpoint(CHECKPOINT_SOURCE, &external_id)?
        .is_some_and(|cp| cp.hash == hash)
        && dest.is_file()
    {
        stats.skipped += 1;
        return Ok(());
    }

    write_imported(vault, &dest, &note.text, writer, stats)?;

    let mtime = mtime_secs(file)?;
    writer.set_checkpoint(CHECKPOINT_SOURCE, &external_id, hash, mtime)?;
    Ok(())
}

fn write_imported(
    vault: &Path,
    dest: &Path,
    out: &str,
    writer: &Writer,
    stats: &mut Stats,
) -> Result<()> {
    let scanned = redact::redact(out);
    let dest_same =
        dest.is_file() && fs::read(dest).is_ok_and(|existing| existing == scanned.text.as_bytes());
    if dest_same {
        stats.skipped += 1;
        return Ok(());
    }
    atomic_write(dest, scanned.text.as_bytes())?;
    stats.written += 1;
    if !scanned.rules.is_empty() {
        writer.log_event(
            Db::Index,
            "redact",
            &scanned.payload(&vault_event_path(vault, dest)),
        )?;
    }
    Ok(())
}

fn vault_event_path(vault: &Path, dest: &Path) -> String {
    match dest.strip_prefix(vault) {
        Ok(rel) => format!("vault/{}", rel.display()),
        Err(_) => dest.display().to_string(),
    }
}

fn count_md(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| entry.path().extension().and_then(|e| e.to_str()) == Some("md"))
        .count()
}

// Claude encodes a cwd by replacing every non-alphanumeric char with '-'
pub(crate) fn repo_for(encoded: &str, roots: &Roots, repos: &[String]) -> Option<String> {
    if should_skip(encoded) {
        return None;
    }
    if let Some((prefix, _)) = encoded.split_once("--claude-worktrees-") {
        return repo_for(prefix, roots, repos);
    }
    for root in &roots.worktrees {
        if let Some((_, rest)) = encoded.split_once(&root.marker) {
            return worktree_repo(rest, roots, repos);
        }
    }
    for root in &roots.repos {
        if let Some((_, rest)) = encoded.split_once(&root.marker) {
            if rest.is_empty() {
                return None;
            }
            return project_repo(rest, &root.path).or_else(|| longest_repo(rest, repos));
        }
    }
    None
}

pub(crate) fn should_skip(encoded: &str) -> bool {
    encoded == "-"
        || encoded.contains("--claude-jobs-")
        || encoded.starts_with("-tmp-")
        || encoded.starts_with("-private-tmp-")
        || encoded.starts_with("-private-var-folders-")
        || encoded.starts_with("-var-folders-")
        || encoded.starts_with("-var-tmp-")
        || encoded.contains("-T--tmp")
}

fn worktree_repo(rest: &str, roots: &Roots, repos: &[String]) -> Option<String> {
    for root in &roots.worktrees {
        if let Some(path) = match_under(&root.path, rest)
            && let Ok(rel) = path.strip_prefix(&root.path)
            && let Some(name) = rel.components().next()
            && let Some(name) = name.as_os_str().to_str()
        {
            return Some(name.to_string());
        }
    }
    longest_repo(rest, repos)
}

fn project_repo(rest: &str, projects: &Path) -> Option<String> {
    match_under(projects, rest).and_then(|path| {
        path.strip_prefix(projects).ok().and_then(|rel| {
            rel.components()
                .next()
                .and_then(|name| name.as_os_str().to_str())
                .map(str::to_string)
        })
    })
}

fn longest_repo(rest: &str, repos: &[String]) -> Option<String> {
    repos.iter().find_map(|repo| {
        let enc = encode_segment(repo);
        if rest == enc || rest.starts_with(&format!("{enc}-")) {
            Some(repo.clone())
        } else {
            None
        }
    })
}

pub(crate) fn known_repos(roots: &Roots) -> Vec<String> {
    let mut names = Vec::new();
    for root in &roots.repos {
        push_dir_names(&mut names, &root.path);
        if let Ok(entries) = fs::read_dir(&root.path) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    push_dir_names(&mut names, &entry.path());
                }
            }
        }
    }
    for root in &roots.worktrees {
        push_dir_names(&mut names, &root.path);
    }
    names.sort_by_key(|name| Reverse(name.len()));
    names.dedup();
    names
}

fn push_dir_names(names: &mut Vec<String>, dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        names.push(name.to_string());
    }
}

fn match_under(root: &Path, encoded_rest: &str) -> Option<PathBuf> {
    if encoded_rest.is_empty() || !root.is_dir() {
        return None;
    }
    let mut current = root.to_path_buf();
    let mut rest = encoded_rest;
    let mut matched = false;
    while let Some((enc, path)) = best_child(&current, rest) {
        matched = true;
        current = path;
        if rest == enc {
            return Some(current);
        }
        rest = rest.get(enc.len() + 1..).unwrap_or("");
        if rest.is_empty() {
            return Some(current);
        }
    }
    if matched { Some(current) } else { None }
}

fn best_child(dir: &Path, rest: &str) -> Option<(String, PathBuf)> {
    let mut best: Option<(String, PathBuf)> = None;
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let enc = encode_segment(name);
        if rest == enc || rest.starts_with(&format!("{enc}-")) {
            let take = best
                .as_ref()
                .is_none_or(|(prev, _)| enc.len() >= prev.len());
            if take {
                best = Some((enc, entry.path()));
            }
        }
    }
    best
}

fn encode_segment(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

pub(crate) fn mtime_secs(path: &Path) -> Result<i64> {
    let ts = fs::metadata(path)
        .with_context(|| format!("stat {}", path.display()))?
        .modified()
        .with_context(|| format!("mtime {}", path.display()))?
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    Ok(i64::try_from(ts).unwrap_or(i64::MAX))
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::store::sqlite::open_reader;
    use crate::{config, text::redact};

    struct Tree {
        _dir: tempfile::TempDir,
        config: Config,
        home: PathBuf,
        claude: PathBuf,
        vault: PathBuf,
    }

    impl Tree {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            let claude = dir.path().join("claude/projects");
            let vault = dir.path().join("vault");
            let data = dir.path().join("data");
            fs::create_dir_all(home.join("Projects/webapp/md/pds")).unwrap();
            fs::create_dir_all(home.join("Projects/acme/ledger")).unwrap();
            fs::create_dir_all(home.join("Projects/tools")).unwrap();
            fs::create_dir_all(home.join("Projects/tools-shared")).unwrap();
            fs::create_dir_all(home.join(".grok/worktrees/webapp/gh-issue-1")).unwrap();
            fs::create_dir_all(home.join(".worktrees/webapp/feat-x")).unwrap();
            fs::create_dir_all(home.join("Projects/photo-cloud")).unwrap();
            fs::create_dir_all(&claude).unwrap();
            fs::create_dir_all(&vault).unwrap();
            fs::create_dir_all(&data).unwrap();
            let config = config::parse(&format!(
                r#"
vault = "{}"
data_dir = "{}"
[[sources]]
name = "vault"
path = "{}"
glob = "**/*.md"
scope = "global"
read_only = false
"#,
                vault.display(),
                data.display(),
                vault.display()
            ))
            .unwrap();
            Self {
                _dir: dir,
                config,
                home,
                claude,
                vault,
            }
        }

        fn write_memory(&self, encoded: &str, name: &str, content: &str) {
            let dir = self.claude.join(encoded).join("memory");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(name), content).unwrap();
        }
    }

    fn project_note(body: &str) -> String {
        format!("---\nname: rule\nmetadata:\n  type: feedback\n---\n\n{body}\n")
    }

    fn user_note(body: &str) -> String {
        format!("---\nname: profile\ntype: user\n---\n\n{body}\n")
    }

    fn checkpoints(path: &Path) -> Vec<(String, String, String)> {
        let conn = open_reader(path).unwrap();
        let mut stmt = conn
            .prepare("SELECT source, external_id, hash FROM checkpoints ORDER BY external_id")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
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
    }

    #[test]
    fn maps_project_and_worktrees_to_the_same_repo() {
        let tree = Tree::new();
        let roots = Roots::defaults(&tree.home);
        let repos = known_repos(&roots);
        assert_eq!(
            repo_for("-home-alice-Projects-webapp", &roots, &repos).as_deref(),
            Some("webapp")
        );
        assert_eq!(
            repo_for(
                "-home-alice--grok-worktrees-webapp-gh-issue-1",
                &roots,
                &repos
            )
            .as_deref(),
            Some("webapp")
        );
        assert_eq!(
            repo_for("-home-alice--worktrees-webapp-feat-x", &roots, &repos).as_deref(),
            Some("webapp")
        );
        assert_eq!(
            repo_for(
                "-home-alice-Projects-webapp--claude-worktrees-justfile",
                &roots,
                &repos
            )
            .as_deref(),
            Some("webapp")
        );
        assert_eq!(
            repo_for("-home-alice-Projects-photo-cloud", &roots, &repos).as_deref(),
            Some("photo-cloud")
        );
        assert_eq!(
            repo_for("-home-alice-Projects-webapp-md-pds", &roots, &repos).as_deref(),
            Some("webapp")
        );
        assert_eq!(
            repo_for("-home-alice-Projects-acme-ledger", &roots, &repos).as_deref(),
            Some("acme")
        );
        assert_eq!(
            repo_for("-home-alice-Projects-tools-shared", &roots, &repos).as_deref(),
            Some("tools-shared")
        );
        assert_eq!(repo_for("-private-tmp-scratch", &roots, &repos), None);
        assert_eq!(repo_for("-private-tmp-scratch-repo", &roots, &repos), None);
        assert_eq!(
            repo_for("-home-alice--claude-jobs-abc-tmp-repo", &roots, &repos),
            None
        );
    }

    #[test]
    fn imports_project_and_worktree_into_the_same_repo_and_skips_tmp() {
        let tree = Tree::new();
        tree.write_memory(
            "-home-alice-Projects-webapp",
            "rule.md",
            &project_note("from the real project"),
        );
        tree.write_memory(
            "-home-alice--grok-worktrees-webapp-gh-issue-1",
            "worktree.md",
            &project_note("from the shop worktree"),
        );
        tree.write_memory(
            "-home-alice--worktrees-webapp-feat-x",
            "cow.md",
            &project_note("from the git-cow worktree"),
        );
        tree.write_memory("-private-tmp-scratch", "tmp.md", &project_note("from tmp"));
        tree.write_memory(
            "-home-alice--claude-jobs-abc-tmp-repo",
            "job.md",
            &project_note("from a job"),
        );
        tree.write_memory(
            "-home-alice-Projects-webapp",
            "profile.md",
            &user_note("I live in Springfield"),
        );
        tree.write_memory(
            "-home-alice-Projects-webapp-md-pds",
            "nested.md",
            &project_note("from a nested cwd"),
        );
        tree.write_memory(
            "-home-alice-Projects-webapp",
            "MEMORY.md",
            "- [rule](rule.md)\n",
        );

        let stats = claude_memory(&tree.config, &tree.claude, &tree.home).unwrap();
        assert_eq!(
            stats,
            Stats {
                written: 6,
                skipped: 0,
                ignored: 2,
            }
        );

        let rule = tree.vault.join("projects/webapp/memory/rule.md");
        let worktree = tree.vault.join("projects/webapp/memory/worktree.md");
        let cow = tree.vault.join("projects/webapp/memory/cow.md");
        let nested = tree.vault.join("projects/webapp/memory/nested.md");
        let index = tree.vault.join("projects/webapp/memory/MEMORY.md");
        let profile = tree.vault.join("global/profile.md");
        assert!(rule.exists());
        assert!(worktree.exists());
        assert!(cow.exists());
        assert!(nested.exists());
        assert!(index.exists());
        assert!(profile.exists());
        assert!(!tree.vault.join("projects/webapp/memory/tmp.md").exists());
        assert!(!tree.vault.join("projects/webapp/memory/job.md").exists());
        assert!(!tree.vault.join("projects/md/memory/nested.md").exists());
        assert!(!tree.vault.join("projects/pds/memory/nested.md").exists());

        let rule_text = fs::read_to_string(&rule).unwrap();
        assert!(rule_text.contains("from the real project"));
        assert!(rule_text.contains("scope: project\n"));
        assert!(rule_text.contains("project: webapp\n"));
        assert!(rule_text.contains("agent: claude\n"));
        assert!(
            rule_text.contains("source: \"claude:memory/-home-alice-Projects-webapp/rule.md\"")
        );
        assert!(rule_text.contains("name: rule\n"));
        assert!(rule_text.contains("  type: feedback\n"));

        let profile_text = fs::read_to_string(&profile).unwrap();
        assert!(profile_text.contains("scope: global\n"));
        assert!(profile_text.contains("project: webapp\n"));
        assert!(profile_text.contains("I live in Springfield"));

        let nested_text = fs::read_to_string(&nested).unwrap();
        assert!(nested_text.contains("from a nested cwd"));
        assert!(nested_text.contains("project: webapp\n"));
        assert!(
            nested_text
                .contains("source: \"claude:memory/-home-alice-Projects-webapp-md-pds/nested.md\"")
        );

        let index_text = fs::read_to_string(&index).unwrap();
        assert!(index_text.starts_with("---\nscope: project\n"));
        assert!(index_text.contains("- [rule](rule.md)\n"));

        let cps = checkpoints(&tree.config.index_db());
        assert_eq!(cps.len(), 6);
        assert!(cps.iter().all(|(source, _, _)| source == CHECKPOINT_SOURCE));
        assert!(
            cps.iter()
                .any(|(_, id, _)| id == "-home-alice-Projects-webapp/rule.md")
        );
        assert!(cps.iter().any(|(_, id, _)| {
            id == "-home-alice--grok-worktrees-webapp-gh-issue-1/worktree.md"
        }));
    }

    #[test]
    fn second_run_with_no_changes_writes_nothing() {
        let tree = Tree::new();
        tree.write_memory(
            "-home-alice-Projects-webapp",
            "rule.md",
            &project_note("from the real project"),
        );
        tree.write_memory(
            "-home-alice--grok-worktrees-webapp-gh-issue-1",
            "worktree.md",
            &project_note("from the shop worktree"),
        );
        tree.write_memory("-private-tmp-scratch", "tmp.md", &project_note("from tmp"));

        let first = claude_memory(&tree.config, &tree.claude, &tree.home).unwrap();
        assert_eq!(first.written, 2);
        assert_eq!(first.ignored, 1);

        let rule = tree.vault.join("projects/webapp/memory/rule.md");
        let worktree = tree.vault.join("projects/webapp/memory/worktree.md");
        let rule_before = fs::read(&rule).unwrap();
        let worktree_before = fs::read(&worktree).unwrap();
        let rule_mtime = fs::metadata(&rule).unwrap().modified().unwrap();
        let worktree_mtime = fs::metadata(&worktree).unwrap().modified().unwrap();
        let cps_before = checkpoints(&tree.config.index_db());

        let second = claude_memory(&tree.config, &tree.claude, &tree.home).unwrap();
        assert_eq!(
            second,
            Stats {
                written: 0,
                skipped: 2,
                ignored: 1,
            }
        );
        assert_eq!(fs::read(&rule).unwrap(), rule_before);
        assert_eq!(fs::read(&worktree).unwrap(), worktree_before);
        assert_eq!(fs::metadata(&rule).unwrap().modified().unwrap(), rule_mtime);
        assert_eq!(
            fs::metadata(&worktree).unwrap().modified().unwrap(),
            worktree_mtime
        );
        assert_eq!(checkpoints(&tree.config.index_db()), cps_before);
    }

    #[test]
    fn a_changed_source_file_is_written_again() {
        let tree = Tree::new();
        tree.write_memory(
            "-home-alice-Projects-webapp",
            "rule.md",
            &project_note("first"),
        );
        let first = claude_memory(&tree.config, &tree.claude, &tree.home).unwrap();
        assert_eq!(first.written, 1);
        tree.write_memory(
            "-home-alice-Projects-webapp",
            "rule.md",
            &project_note("second"),
        );
        let second = claude_memory(&tree.config, &tree.claude, &tree.home).unwrap();
        assert_eq!(
            second,
            Stats {
                written: 1,
                skipped: 0,
                ignored: 0,
            }
        );
        let text = fs::read_to_string(tree.vault.join("projects/webapp/memory/rule.md")).unwrap();
        assert!(text.contains("second"));
        assert!(!text.contains("first"));
    }

    #[test]
    fn import_redacts_secrets_from_the_vault_file() {
        let tree = Tree::new();
        let (body, secrets) = redact::fixture_body();
        tree.write_memory(
            "-home-alice-Projects-webapp",
            "leaked.md",
            &project_note(&body),
        );
        let stats = claude_memory(&tree.config, &tree.claude, &tree.home).unwrap();
        assert_eq!(stats.written, 1);
        let text = fs::read_to_string(tree.vault.join("projects/webapp/memory/leaked.md")).unwrap();
        for secret in &secrets {
            assert!(!text.contains(secret), "{text}");
        }
        assert!(text.contains("[REDACTED:aws-access-token]"), "{text}");
        assert!(text.contains("[REDACTED:github-pat]"), "{text}");
        assert!(text.contains("[REDACTED:private-key]"), "{text}");
        let payload: String = open_reader(&tree.config.index_db())
            .unwrap()
            .query_row(
                "SELECT payload FROM events WHERE kind = 'redact'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let json: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(json["path"], "vault/projects/webapp/memory/leaked.md");
        assert!(json["count"].as_u64().unwrap() >= 3, "{payload}");
    }
}
