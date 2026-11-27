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
use crate::vault::repo::repo_of_project;
use crate::vault::write::memory_note;

pub const CHECKPOINT_SOURCE: &str = "claude-memory";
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
        let Some(repo) = repo_of_project(&dir, home) else {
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
    use std::process::Command;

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
            let git = Command::new("git")
                .arg("-C")
                .arg(home.join("Projects/webapp"))
                .args(["init", "-q"])
                .status()
                .unwrap();
            assert!(git.success(), "git init");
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
            // The folder's transcript records where Claude ran, under the test home
            let cwd = match encoded {
                "-home-alice-Projects-webapp" => self.home.join("Projects/webapp"),
                "-home-alice-Projects-webapp-md-pds" => self.home.join("Projects/webapp/md/pds"),
                "-home-alice--grok-worktrees-webapp-gh-issue-1" => {
                    self.home.join(".grok/worktrees/webapp/gh-issue-1")
                }
                "-home-alice--worktrees-webapp-feat-x" => {
                    self.home.join(".worktrees/webapp/feat-x")
                }
                "-home-alice--claude-jobs-abc-tmp-repo" => {
                    self.home.join(".claude/jobs/abc/tmp/repo")
                }
                "-private-tmp-scratch" => PathBuf::from("/private/tmp/scratch"),
                other => panic!("no cwd for {other}"),
            };
            fs::write(
                self.claude.join(encoded).join("t.jsonl"),
                format!("{{\"cwd\":\"{}\"}}\n", cwd.display()),
            )
            .unwrap();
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
