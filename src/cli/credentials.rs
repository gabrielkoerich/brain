use std::io::{ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::{env, fs};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Default)]
struct File {
    url: Option<String>,
    token: Option<String>,
}

/// `$XDG_CONFIG_HOME/brain/credentials`, or `~/.config/brain/credentials`
pub(crate) fn path() -> Option<PathBuf> {
    let base = match env::var_os("XDG_CONFIG_HOME").filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(env::var_os("HOME").filter(|dir| !dir.is_empty())?).join(".config"),
    };
    Some(base.join("brain/credentials"))
}

fn clean(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env(name: &str) -> Option<String> {
    clean(env::var(name).ok())
}

/// The server URL and token. A variable that is set wins over the file, and the file is read
/// only when one of them is missing. A file that others can read is an error
pub(crate) fn resolve() -> Result<(Option<String>, Option<String>)> {
    resolve_with(env("BRAIN_URL"), env("BRAIN_TOKEN"), path().as_deref())
}

pub(crate) fn resolve_with(
    url: Option<String>,
    token: Option<String>,
    file: Option<&Path>,
) -> Result<(Option<String>, Option<String>)> {
    if url.is_some() && token.is_some() {
        return Ok((url, token));
    }
    let Some(file) = file else {
        return Ok((url, token));
    };
    let stored = load(file)?;
    Ok((url.or(clean(stored.url)), token.or(clean(stored.token))))
}

fn load(path: &Path) -> Result<File> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(File::default()),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        bail!(
            "{} is readable by others (mode {mode:04o}) and was not used. Run: chmod 600 {}",
            path.display(),
            path.display()
        );
    }
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("{} is not valid TOML", path.display()))
}

/// Write the file with mode 0600 from the first byte, then rename it over the old one. An empty
/// `token` saves the URL alone, the login of a machine on a network the server trusts
pub(crate) fn write(path: &Path, url: &str, token: &str) -> Result<()> {
    let text = toml::to_string(&File {
        url: Some(url.to_string()),
        token: clean(Some(token.to_string())),
    })?;
    let parent = path.parent().context("credentials path has no parent")?;
    fs::create_dir_all(parent)?;
    let tmp = path.with_extension("tmp");
    let _ = fs::remove_file(&tmp);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_wins_and_the_file_fills_the_gap() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("credentials");
        write(&file, "https://file", "file-token").unwrap();

        let (url, token) = resolve_with(None, None, Some(&file)).unwrap();
        assert_eq!(url.as_deref(), Some("https://file"));
        assert_eq!(token.as_deref(), Some("file-token"));

        let (url, token) = resolve_with(Some("https://env".into()), None, Some(&file)).unwrap();
        assert_eq!(url.as_deref(), Some("https://env"));
        assert_eq!(token.as_deref(), Some("file-token"));

        let (url, token) = resolve_with(Some("u".into()), Some("t".into()), Some(&file)).unwrap();
        assert_eq!((url.as_deref(), token.as_deref()), (Some("u"), Some("t")));
    }

    #[test]
    fn a_file_others_can_read_is_refused_and_a_missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("credentials");
        assert_eq!(resolve_with(None, None, Some(&file)).unwrap(), (None, None));

        fs::write(&file, "url = \"https://x\"\ntoken = \"secret\"\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let err = resolve_with(None, None, Some(&file)).unwrap_err();
        assert!(err.to_string().contains("chmod 600"), "{err:#}");
        assert!(!err.to_string().contains("secret"));

        fs::set_permissions(&file, fs::Permissions::from_mode(0o400)).unwrap();
        assert!(resolve_with(None, None, Some(&file)).unwrap().1.is_some());
    }

    #[test]
    fn a_login_with_no_token_saves_the_url_alone() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("credentials");
        write(&file, "https://a", "old").unwrap();
        write(&file, "https://brain.example.com", "").unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "url = \"https://brain.example.com\"\n"
        );
        let (url, token) = resolve_with(None, None, Some(&file)).unwrap();
        assert_eq!(url.as_deref(), Some("https://brain.example.com"));
        assert_eq!(token, None);
    }

    #[test]
    fn write_makes_a_0600_file_and_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nested/credentials");
        write(&file, "https://a", "one").unwrap();
        write(&file, "https://b", "two").unwrap();
        let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let (url, token) = resolve_with(None, None, Some(&file)).unwrap();
        assert_eq!(
            (url.as_deref(), token.as_deref()),
            (Some("https://b"), Some("two"))
        );
    }
}
