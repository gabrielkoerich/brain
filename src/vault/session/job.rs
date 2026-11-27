//! `LaunchAgent` that runs `brain collect` on the Mac, where the session files live

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::vault::import::{REPO_ROOTS_ENV, WORKTREE_ROOTS_ENV};

pub const LABEL: &str = "dev.brain.collect";
pub const INTERVAL_SECS: u32 = 900;

pub fn agent_path(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

pub(super) fn log_path(home: &Path) -> PathBuf {
    home.join("Library/Logs/brain-collect.log")
}

pub fn plist(
    exe: &Path,
    home: &Path,
    url: &str,
    token: &str,
    roots: &[(&str, String)],
    log: &Path,
) -> String {
    let exe = xml(&exe.to_string_lossy());
    let home = xml(&home.to_string_lossy());
    let url = xml(url);
    // A login with no token leaves the variable out, and the job sends no bearer header
    let token = if token.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\n    <key>BRAIN_TOKEN</key>\n    <string>{}</string>",
            xml(token)
        )
    };
    // launchd starts the job with none of the shell's variables, so the roots that setup saw go in the plist
    let mut env = String::new();
    for (key, value) in roots {
        for part in [
            "\n    <key>",
            key,
            "</key>\n    <string>",
            &xml(value),
            "</string>",
        ] {
            env.push_str(part);
        }
    }
    let log = xml(&log.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>collect</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>HOME</key>
    <string>{home}</string>
    <key>BRAIN_URL</key>
    <string>{url}</string>{token}{env}
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>StartInterval</key>
  <integer>{INTERVAL_SECS}</integer>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#
    )
}

/// Whether launchd loads or unloads the agent along with its plist, which only macOS has
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Launchd {
    Load,
    Skip,
}

pub fn install(
    home: &Path,
    exe: &Path,
    url: &str,
    token: &str,
    launchd: Launchd,
) -> Result<PathBuf> {
    if url.trim().is_empty() {
        bail!("BRAIN_URL is missing");
    }

    let path = agent_path(home);
    let log = log_path(home);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    if let Some(parent) = log.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let roots: Vec<(&str, String)> = [WORKTREE_ROOTS_ENV, REPO_ROOTS_ENV]
        .into_iter()
        .filter_map(|key| {
            env::var(key)
                .ok()
                .filter(|value| !value.is_empty())
                .map(|value| (key, value))
        })
        .collect();
    write_private(&path, plist(exe, home, url, token, &roots, &log).as_bytes())?;
    if launchd == Launchd::Load {
        load_agent(&path)?;
    }
    Ok(path)
}

pub fn uninstall(home: &Path, launchd: Launchd) -> Result<Option<PathBuf>> {
    let path = agent_path(home);
    if !path.exists() {
        return Ok(None);
    }
    if launchd == Launchd::Load {
        let _ = bootout(&path);
    }
    fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
    Ok(Some(path))
}

// The plist holds the token, so the file is created 0600 before any byte is written
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("plist.tmp");
    let _ = fs::remove_file(&tmp);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("create {}", tmp.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("write {}", tmp.display()))?;
    file.sync_all()
        .with_context(|| format!("sync {}", tmp.display()))?;
    drop(file);
    fs::rename(&tmp, path).with_context(|| format!("rename {}", tmp.display()))
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn load_agent(path: &Path) -> Result<()> {
    let _ = bootout(path);
    let domain = user_domain()?;
    let status = Command::new("launchctl")
        .args(["bootstrap", &domain, &path.to_string_lossy()])
        .status()
        .context("launchctl bootstrap")?;
    if !status.success() {
        bail!("launchctl bootstrap failed");
    }
    Ok(())
}

fn bootout(path: &Path) -> Result<()> {
    let domain = user_domain()?;
    let _ = Command::new("launchctl")
        .args(["bootout", &domain, &path.to_string_lossy()])
        .status();
    Ok(())
}

fn user_domain() -> Result<String> {
    let output = Command::new("id").arg("-u").output().context("id -u")?;
    let uid = String::from_utf8(output.stdout)
        .context("id -u")?
        .trim()
        .to_string();
    if uid.is_empty() {
        bail!("id -u returned nothing");
    }
    Ok(format!("gui/{uid}"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn install_writes_the_plist_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = install(
            dir.path(),
            Path::new("/bin/brain"),
            "http://x",
            "tok",
            Launchd::Skip,
        )
        .unwrap();
        let mode = fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn plist_runs_collect_on_an_interval_with_the_server_env() {
        let text = plist(
            Path::new("/opt/homebrew/bin/brain"),
            Path::new("/home/alice"),
            "https://brain.example/&x",
            "tok<en>",
            &[],
            Path::new("/home/alice/Library/Logs/brain-collect.log"),
        );
        assert!(text.contains("<string>dev.brain.collect</string>"));
        assert!(text.contains("<string>/opt/homebrew/bin/brain</string>"));
        assert!(text.contains("<string>collect</string>"));
        assert!(text.contains("<key>StartInterval</key>"));
        assert!(text.contains(&format!("<integer>{INTERVAL_SECS}</integer>")));
        assert!(text.contains("<string>https://brain.example/&amp;x</string>"));
        assert!(text.contains("<string>tok&lt;en&gt;</string>"));
        assert!(text.contains("<string>/home/alice</string>"));
        assert!(text.contains("<key>BRAIN_URL</key>"));
        assert!(text.contains("<key>BRAIN_TOKEN</key>"));
        assert!(text.contains("<key>RunAtLoad</key>"));
    }

    #[test]
    fn plist_keeps_the_roots_setup_was_given() {
        let text = plist(
            Path::new("/bin/brain"),
            Path::new("/home/alice"),
            "http://x",
            "",
            &[(WORKTREE_ROOTS_ENV, "~/.worktrees:~/w&t".to_string())],
            Path::new("/home/alice/brain-collect.log"),
        );
        assert!(
            text.contains("<key>BRAIN_WORKTREE_ROOTS</key>\n    <string>~/.worktrees:~/w&amp;t</string>\n  </dict>"),
            "{text}"
        );
        assert!(!text.contains(REPO_ROOTS_ENV), "{text}");
    }

    #[test]
    fn a_login_with_no_token_installs_an_agent_with_the_url_alone() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let exe = home.join("bin/brain");
        let path = install(home, &exe, "http://127.0.0.1:8787", "", Launchd::Skip).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("<key>BRAIN_URL</key>"), "{text}");
        assert!(!text.contains("BRAIN_TOKEN"), "{text}");
        assert!(
            text.contains("<string>http://127.0.0.1:8787</string>\n  </dict>"),
            "{text}"
        );
    }

    #[test]
    fn install_writes_the_agent_without_loading_it() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let exe = home.join("bin/brain");
        let path = install(home, &exe, "http://127.0.0.1:8787", "secret", Launchd::Skip).unwrap();
        assert_eq!(path, agent_path(home));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("<string>collect</string>"));
        assert!(text.contains("<string>secret</string>"));
        let removed = uninstall(home, Launchd::Skip).unwrap();
        assert_eq!(removed, Some(path.clone()));
        assert!(!path.exists());
        assert!(uninstall(home, Launchd::Skip).unwrap().is_none());
    }

    #[test]
    fn install_refuses_a_blank_url() {
        let dir = tempfile::tempdir().unwrap();
        let err = install(
            dir.path(),
            Path::new("/bin/brain"),
            "  ",
            "tok",
            Launchd::Skip,
        )
        .unwrap_err();
        assert!(err.to_string().contains("BRAIN_URL"), "{err:#}");
    }
}
