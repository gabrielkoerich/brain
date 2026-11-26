use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{fs, process};

use anyhow::{Context, Result, bail};

use crate::store::jobs::Jobs;

/// How long writes sit in the vault before one git commit
pub(super) const GIT_EVERY: Duration = Duration::from_secs(180);

pub(super) struct GitState {
    pub(super) vault: PathBuf,
    pub(super) dirty: bool,
    pub(super) last: Instant,
    pub(super) jobs: Arc<Jobs>,
}

impl GitState {
    pub(super) fn commit(&mut self) -> Result<()> {
        let result = commit_vault(&self.vault, &self.jobs.git_program());
        match &result {
            Ok(()) => {
                self.dirty = false;
                self.last = Instant::now();
                self.jobs.mark_clean();
                self.jobs.ok("git");
            }
            Err(err) => self.jobs.fail("git", err, Some(&self.vault)),
        }
        result
    }
}

pub(super) fn maybe_commit(git: &mut Option<GitState>) {
    let Some(git) = git.as_mut() else {
        return;
    };
    if git.dirty
        && git.last.elapsed() >= GIT_EVERY
        && let Err(err) = git.commit()
    {
        eprintln!("git commit: {err:#}");
    }
}

impl Drop for GitState {
    fn drop(&mut self) {
        if !self.dirty {
            return;
        }
        if let Err(err) = self.commit() {
            eprintln!("git commit: {err:#}");
        }
    }
}

fn commit_vault(vault: &Path, program: &OsStr) -> Result<()> {
    fs::create_dir_all(vault).with_context(|| format!("create {}", vault.display()))?;
    if !vault.join(".git").exists() {
        let out = git(program, vault, &["init"])?;
        if !out.status.success() {
            bail!("git init: {}", String::from_utf8_lossy(&out.stderr));
        }
    }
    let out = git(program, vault, &["add", "-A"])?;
    if !out.status.success() {
        bail!("git add: {}", String::from_utf8_lossy(&out.stderr));
    }
    let out = git(
        program,
        vault,
        &[
            "-c",
            "user.name=brain",
            "-c",
            "user.email=brain@localhost",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--no-verify",
            "-m",
            "vault",
        ],
    )?;
    if out.status.success() {
        return Ok(());
    }
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if text.contains("nothing to commit") || text.contains("nothing added to commit") {
        return Ok(());
    }
    bail!("git commit: {text}");
}

fn git(program: &OsStr, vault: &Path, args: &[&str]) -> Result<Output> {
    process::Command::new(program)
        .arg("-C")
        .arg(vault)
        .args(args)
        .env("GIT_AUTHOR_NAME", "brain")
        .env("GIT_AUTHOR_EMAIL", "brain@localhost")
        .env("GIT_COMMITTER_NAME", "brain")
        .env("GIT_COMMITTER_EMAIL", "brain@localhost")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .context("run git")
}
