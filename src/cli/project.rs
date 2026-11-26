use std::env;
use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;

/// The project of a directory: the repo its git remote points at, else the repo directory's name.
/// A worktree shares the remote with its repo, so any worktree checkout gives the repo's name
pub(crate) fn detect(dir: &Path) -> Option<String> {
    remote_url(dir)
        .as_deref()
        .and_then(name_from_url)
        .or_else(|| repo_dir_name(dir))
}

/// `BRAIN_PROJECT` wins, so a checkout whose remote carries another name can still say what it is
pub(crate) fn current() -> Option<String> {
    current_in(&env::current_dir().ok()?)
}

/// `current` for a session that started in `dir`
pub(crate) fn current_in(dir: &Path) -> Option<String> {
    if let Some(name) = from_env() {
        return Some(name);
    }

    detect(dir)
}

fn from_env() -> Option<String> {
    env::var("BRAIN_PROJECT")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn remote_url(dir: &Path) -> Option<String> {
    if let Some(url) = git_line(dir, &["remote", "get-url", "origin"]) {
        return Some(url);
    }

    let first = git_line(dir, &["remote"])?;
    git_line(dir, &["remote", "get-url", &first])
}

/// A worktree's common dir is the repo's own `.git`, so its parent names the repo with no remote
fn repo_dir_name(dir: &Path) -> Option<String> {
    let common = git_line(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let path = Path::new(&common);
    let repo = if path.file_name() == Some(OsStr::new(".git")) {
        path.parent()?
    } else {
        path
    };
    name(repo.file_name()?.to_str()?)
}

fn name_from_url(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/');
    name(url.rsplit(['/', ':']).find(|part| !part.is_empty())?)
}

fn name(part: &str) -> Option<String> {
    let part = part.strip_suffix(".git").unwrap_or(part);
    if part.is_empty() || part == "." || part == ".." {
        return None;
    }

    Some(part.to_string())
}

fn git_line(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }

    let text = String::from_utf8(out.stdout).ok()?;
    let line = text.lines().next()?.trim();
    if line.is_empty() {
        None
    } else {
        Some(line.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "brain")
            .env("GIT_AUTHOR_EMAIL", "brain@localhost")
            .env("GIT_COMMITTER_NAME", "brain")
            .env("GIT_COMMITTER_EMAIL", "brain@localhost")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn repo(dir: &Path, remote: Option<&str>) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q", "-b", "main"]);
        if let Some(remote) = remote {
            git(dir, &["remote", "add", "origin", remote]);
        }
        fs::write(dir.join("README.md"), "repo\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-qm", "first"]);
        dir.to_path_buf()
    }

    #[test]
    fn a_remote_url_gives_the_repo_name() {
        for (url, want) in [
            ("https://github.com/alice/project-a.git", "project-a"),
            ("https://github.com/alice/project-a", "project-a"),
            ("git@github.com:alice/project-a.git", "project-a"),
            ("ssh://git@github.com/alice/project-a.git", "project-a"),
            ("https://github.com/alice/project-a/", "project-a"),
            ("/home/alice/Projects/project-a", "project-a"),
        ] {
            assert_eq!(name_from_url(url).as_deref(), Some(want), "{url}");
        }
        assert_eq!(name_from_url(""), None);
        assert_eq!(name_from_url("/"), None);
    }

    #[test]
    fn a_worktree_resolves_to_the_repo_of_its_remote() {
        let dir = tempfile::tempdir().unwrap();
        let main = repo(
            &dir.path().join("Projects/project-a"),
            Some("git@github.com:alice/project-a.git"),
        );
        let worktree = dir.path().join(".worktrees/project-a/gh-issue-23");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "gh-issue-23",
                worktree.to_str().unwrap(),
            ],
        );
        assert_eq!(detect(&main).as_deref(), Some("project-a"));
        assert_eq!(detect(&worktree).as_deref(), Some("project-a"));
        assert_eq!(detect(&worktree.join("src")), None, "src does not exist");
    }

    #[test]
    fn without_a_remote_the_repo_directory_names_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let main = repo(&dir.path().join("Projects/infra"), None);
        let worktree = dir.path().join(".worktrees/infra/feat-x");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat-x",
                worktree.to_str().unwrap(),
            ],
        );
        assert_eq!(detect(&main).as_deref(), Some("infra"));
        assert_eq!(detect(&worktree).as_deref(), Some("infra"));
    }

    #[test]
    fn a_directory_outside_a_repo_has_no_project() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("scratch");
        fs::create_dir_all(&plain).unwrap();
        assert_eq!(detect(&plain), None);
        assert_eq!(detect(&dir.path().join("missing")), None);
    }
}
