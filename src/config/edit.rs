//! Adds and removes a `[[sources]]` table in the text of `brain.toml`, so every comment and key stays as written

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use toml::Value;

use super::{Config, Daily, SESSIONS, Scope, Source, parse};

const HEADER: &str = "[[sources]]";

/// A folder to index, read in place
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSource {
    pub name: String,
    pub path: PathBuf,
    pub glob: String,
    pub scope: Scope,
    pub project: Option<String>,
    pub url_template: Option<String>,
    pub ui_writable: bool,
}

impl NewSource {
    fn source(&self) -> Source {
        Source {
            name: self.name.clone(),
            path: self.path.clone(),
            glob: self.glob.clone(),
            scope: self.scope,
            project: self.project.clone(),
            scope_rules: Vec::new(),
            url_template: self.url_template.clone(),
            read_only: true,
            ui_writable: self.ui_writable,
            forced_scopes: Vec::new(),
        }
    }

    /// Whether the source would index the file at `rel`
    pub fn holds(&self, rel: &str) -> bool {
        self.source().matches_rel(rel)
    }

    fn table(&self) -> String {
        let quote = |text: &str| Value::String(text.to_string()).to_string();
        let mut lines = vec![
            HEADER.to_string(),
            format!("name = {}", quote(&self.name)),
            format!("path = {}", quote(&self.path.to_string_lossy())),
            format!("glob = {}", quote(&self.glob)),
            format!("scope = {}", quote(self.scope.as_str())),
        ];
        if let Some(project) = &self.project {
            lines.push(format!("project = {}", quote(project)));
        }
        lines.push("read_only = true".to_string());
        if self.ui_writable {
            lines.push("ui_writable = true".to_string());
        }
        if let Some(url_template) = &self.url_template {
            lines.push(format!("url_template = {}", quote(url_template)));
        }
        lines.push(String::new());
        lines.join("\n")
    }
}

/// The folder's own name in lower case, with every other character as a dash
pub fn default_name(path: &Path) -> Option<String> {
    let name: String = path
        .file_name()?
        .to_string_lossy()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let name = name.trim_matches('-');
    (!name.is_empty()).then(|| name.to_string())
}

/// The config text with one more source at its end
pub fn add_source(text: &str, new: &NewSource) -> Result<String> {
    let before = parse(text)?;
    check_name(&before, &new.name)?;
    check_glob(&new.glob, &new.path)?;
    check_path(&before, &new.path)?;

    let newline = newline(text);
    let mut next = text.trim_end().to_string();
    next.push_str(newline);
    next.push_str(newline);
    next.push_str(&new.table().replace('\n', newline));

    let mut want = before.sources;
    want.push(new.source());
    verify(&next, &want)?;
    Ok(next)
}

/**
 * The config text with a `[daily]` table at its end, or None when the file already has one. The
 * owner's own table always stays, also one that only repeats the defaults
 **/
pub fn set_daily(text: &str, daily: &Daily) -> Result<Option<String>> {
    let before = parse(text)?;
    if before.daily != Daily::default()
        || text
            .lines()
            .any(|line| line.trim_start().starts_with("[daily]"))
    {
        return Ok(None);
    }

    let quote = |text: &str| Value::String(text.to_string()).to_string();
    let mut lines = vec![
        "[daily]".to_string(),
        format!("folder = {}", quote(&daily.folder)),
        format!("format = {}", quote(&daily.format)),
    ];
    if let Some(template) = &daily.template {
        lines.push(format!("template = {}", quote(template)));
    }
    lines.push(String::new());
    let newline = newline(text);
    let mut next = text.trim_end().to_string();
    next.push_str(newline);
    next.push_str(newline);
    next.push_str(&lines.join(newline));

    let after = parse(&next).context("the daily notes of the vault do not fit [daily]")?;
    if after.daily != *daily || after.sources != before.sources {
        bail!("the edit would change other keys");
    }
    Ok(Some(next))
}

/// The config text without the source `name`. The vault stays, since every write goes to it
pub fn remove_source(text: &str, name: &str) -> Result<String> {
    let before = parse(text)?;
    let Some(at) = before.sources.iter().position(|source| source.name == name) else {
        let names: Vec<&str> = before
            .sources
            .iter()
            .map(|source| source.name.as_str())
            .collect();
        bail!(
            "no source named {name}. The sources are: {}",
            names.join(", ")
        );
    };
    if same(&before.sources[at].path, &before.vault) {
        bail!("source {name} is the vault, which brain writes to and cannot run without");
    }

    // Each line keeps its own ending, so a CRLF file stays one
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let is_header = |line: &str| line.trim_start().starts_with(HEADER);
    let Some(start) = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| is_header(line))
        .map(|(i, _)| i)
        .nth(at)
    else {
        bail!("{}", by_hand(name));
    };
    let next_table = lines[start + 1..]
        .iter()
        .position(|line| {
            let line = line.trim_start();
            line.starts_with('[') && !line.starts_with("[[sources.")
        })
        .map_or(lines.len(), |i| start + 1 + i);
    // Comments and blank lines above the next table belong to it
    let end = lines[start..next_table]
        .iter()
        .rposition(|line| {
            let line = line.trim();
            !line.is_empty() && !line.starts_with('#')
        })
        .map_or(start + 1, |i| start + i + 1);

    let mut kept: Vec<&str> = lines[..start].to_vec();
    let mut rest = &lines[end..];
    if kept.last().is_none_or(|line| line.trim().is_empty()) {
        while rest.first().is_some_and(|line| line.trim().is_empty()) {
            rest = &rest[1..];
        }
    }
    kept.extend_from_slice(rest);
    let mut next = kept.concat().trim_end().to_string();
    next.push_str(newline(text));

    let mut want = before.sources;
    want.remove(at);
    verify(&next, &want).with_context(|| by_hand(name))?;
    Ok(next)
}

/// Replaces the config file: tmp, then rename, then fsync. A symlink keeps pointing at the new text
pub fn write(path: &Path, text: &str) -> Result<()> {
    let path = fs::canonicalize(path).with_context(|| format!("resolve {}", path.display()))?;
    let mut tmp = path.clone().into_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mode = fs::metadata(&path)
        .with_context(|| format!("read the mode of {}", path.display()))?
        .permissions();
    let mut file = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
    file.set_permissions(mode)
        .with_context(|| format!("set the mode of {}", tmp.display()))?;
    file.write_all(text.as_bytes())
        .with_context(|| format!("write {}", tmp.display()))?;
    file.sync_all()
        .with_context(|| format!("sync {}", tmp.display()))?;
    fs::rename(&tmp, &path).with_context(|| format!("replace {}", path.display()))?;
    if let Some(parent) = path.parent() {
        File::open(parent)
            .and_then(|dir| dir.sync_all())
            .with_context(|| format!("sync {}", parent.display()))?;
    }
    Ok(())
}

fn newline(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

fn by_hand(name: &str) -> String {
    format!("could not find the table of source {name} in the file, edit it by hand")
}

/// The edit is kept only when the new text parses to exactly the sources it should hold
fn verify(text: &str, want: &[Source]) -> Result<()> {
    let after = parse(text).context(
        "the edited config does not parse. Sources written as `sources = [...]` need an edit by hand",
    )?;
    if after.sources != want {
        bail!("the edit would change other sources");
    }
    Ok(())
}

fn check_name(config: &Config, name: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("source name {name:?} must be letters, digits, - and _ only. Pass one with --name");
    }
    if name == SESSIONS {
        bail!("the name {SESSIONS} is taken by the collected sessions. Pass another with --name");
    }
    if let Some(other) = config.source(name) {
        bail!(
            "a source named {name} already exists at {}. Pass another name with --name",
            other.path.display()
        );
    }
    Ok(())
}

/// The forms `file_glob_matches` knows: every note, the top folder, one folder or one file. Any other would index nothing
fn check_glob(glob: &str, source: &Path) -> Result<()> {
    // The matcher takes the two wildcard forms as written, and a backslash only in a path
    if glob == "**/*.md" || glob == "*.md" {
        return Ok(());
    }

    let pattern = glob.replace('\\', "/");
    let path = pattern.strip_suffix("/**").unwrap_or(&pattern);
    // No file's path has an empty part, and the matcher skips every part that starts with a dot
    let plain = path.trim() == path
        && !path.contains('*')
        && path
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.'));
    if !plain {
        bail!(
            "glob {glob} is not supported. Use **/*.md, *.md, <folder>/** or the path of one file inside the folder"
        );
    }
    if path == pattern && source.join(path).is_dir() {
        bail!(
            "glob {glob} names a folder, which matches no file. Use {glob}/** for every file in it"
        );
    }
    Ok(())
}

/// A file under two sources would be indexed twice, so the new folder shares none with brain's own
fn check_path(config: &Config, path: &Path) -> Result<()> {
    for source in &config.sources {
        if same(path, &source.path) {
            bail!(
                "{} is already indexed as source {}",
                path.display(),
                source.name
            );
        }
        if inside(path, &source.path) || inside(&source.path, path) {
            bail!(
                "{} overlaps source {} at {}, and its files would be indexed twice",
                path.display(),
                source.name,
                source.path.display()
            );
        }
    }
    if same(path, &config.data_dir)
        || inside(path, &config.data_dir)
        || inside(&config.data_dir, path)
    {
        bail!(
            "{} overlaps brain's data folder {}",
            path.display(),
            config.data_dir.display()
        );
    }
    Ok(())
}

fn real(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn same(a: &Path, b: &Path) -> bool {
    real(a) == real(b)
}

fn inside(inner: &Path, outer: &Path) -> bool {
    let (inner, outer) = (real(inner), real(outer));
    inner != outer && inner.starts_with(outer)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use tempfile::tempdir;

    use super::*;

    const SAMPLE: &str = include_str!("../../brain.toml.example");
    const MINIMAL: &str = "vault = \"/v\"\ndata_dir = \"/d\"\n\n[[sources]]\nname = \"vault\"\npath = \"/v\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n";

    fn notes(path: &str) -> NewSource {
        NewSource {
            name: "notes".into(),
            path: PathBuf::from(path),
            glob: "**/*.md".into(),
            scope: Scope::Global,
            project: None,
            url_template: None,
            ui_writable: false,
        }
    }

    fn err(result: Result<String>) -> String {
        format!("{:#}", result.unwrap_err())
    }

    #[test]
    fn add_appends_one_read_only_source_and_keeps_every_line() {
        let next = add_source(SAMPLE, &notes("/home/me/my \"notes\"")).unwrap();
        assert!(next.starts_with(SAMPLE.trim_end()), "{next}");

        let config = parse(&next).unwrap();
        assert_eq!(config.sources.len(), 2);
        let source = config.source("notes").unwrap();
        assert_eq!(source.path, PathBuf::from("/home/me/my \"notes\""));
        assert_eq!(source.scope, Scope::Global);
        assert!(source.read_only);
        assert!(!source.ui_writable);
    }

    #[test]
    fn add_writes_the_optional_keys() {
        let new = NewSource {
            scope: Scope::Project,
            project: Some("brain".into()),
            ui_writable: true,
            ..notes("/home/me/docs")
        };
        let config = parse(&add_source(SAMPLE, &new).unwrap()).unwrap();
        let source = config.source("notes").unwrap();
        assert_eq!(source.scope, Scope::Project);
        assert_eq!(source.project.as_deref(), Some("brain"));
        assert!(source.ui_writable);
    }

    #[test]
    fn add_refuses_a_taken_name_and_an_overlapping_folder() {
        let taken = NewSource {
            name: "vault".into(),
            ..notes("/home/me/notes")
        };
        assert!(err(add_source(SAMPLE, &taken)).contains("already exists"));

        let sessions = NewSource {
            name: SESSIONS.into(),
            ..notes("/home/me/notes")
        };
        assert!(err(add_source(SAMPLE, &sessions)).contains("is taken"));

        let slash = NewSource {
            name: "my/notes".into(),
            ..notes("/home/me/notes")
        };
        assert!(err(add_source(SAMPLE, &slash)).contains("--name"));

        let again = add_source(SAMPLE, &notes("/home/me/notes")).unwrap();
        let twice = NewSource {
            name: "other".into(),
            ..notes("/home/me/notes")
        };
        assert!(err(add_source(&again, &twice)).contains("already indexed as source notes"));

        for path in [
            "/srv/data/brain/vault/inbox",
            "/srv/data",
            "/srv/data/brain/raw",
        ] {
            let message = err(add_source(SAMPLE, &notes(path)));
            assert!(message.contains("overlaps"), "{path}: {message}");
        }
    }

    #[test]
    fn remove_takes_out_one_table_with_its_scope_rules() {
        let base = add_source(MINIMAL, &notes("/home/me/notes")).unwrap();
        let ruled = format!(
            "{base}\n[[sources.scope_rules]]\nglob = \"money/**\"\nscope = \"finance\"\n\n# The blog\n[[sources]]\nname = \"blog\"\npath = \"/home/me/blog\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = true\n\n# Last words\n[decay]\nexempt_folders = [\"keep\"]\n"
        );
        assert_eq!(parse(&ruled).unwrap().sources.len(), 3);

        let next = remove_source(&ruled, "notes").unwrap();
        let config = parse(&next).unwrap();
        let names: Vec<&str> = config.sources.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["vault", "blog"]);
        assert!(!next.contains("money/**"), "{next}");
        assert!(
            next.contains("# The blog\n[[sources]]\nname = \"blog\""),
            "{next}"
        );
        assert!(next.contains("# Last words\n[decay]"), "{next}");
        assert!(!next.contains("\n\n\n"), "{next}");

        let last = remove_source(&next, "blog").unwrap();
        assert_eq!(parse(&last).unwrap().sources.len(), 1);
        assert_eq!(parse(&last).unwrap().decay.exempt_folders, ["keep"]);
    }

    #[test]
    fn a_crlf_file_keeps_its_line_endings() {
        let crlf = format!("{MINIMAL}\n[upload]\nmax_bytes = 5\n").replace('\n', "\r\n");
        let added = add_source(&crlf, &notes("/home/me/notes")).unwrap();
        assert!(!added.replace("\r\n", "").contains('\n'), "{added:?}");

        let blog = NewSource {
            name: "blog".into(),
            ..notes("/home/me/blog")
        };
        let both = add_source(&added, &blog).unwrap();
        let removed = remove_source(&both, "notes").unwrap();
        assert!(!removed.replace("\r\n", "").contains('\n'), "{removed:?}");
        assert_eq!(remove_source(&removed, "blog").unwrap(), crlf);
    }

    #[test]
    fn add_refuses_a_glob_brain_cannot_match() {
        for glob in [
            "docs/**/*.md",
            "**\\*.md",
            "**/*.txt",
            "*",
            "",
            "/**",
            "./journal/**",
            "/abs/journal/**",
            "journal//**",
            ".obsidian/**",
            "journal/.x/**",
            " journal/**",
        ] {
            let new = NewSource {
                glob: glob.into(),
                ..notes("/home/me/notes")
            };
            assert!(
                err(add_source(SAMPLE, &new)).contains("not supported"),
                "{glob:?}"
            );
        }
        // A folder named as one file would match nothing
        let dir = tempdir().unwrap();
        fs::create_dir(dir.path().join("journal")).unwrap();
        let folder = NewSource {
            glob: "journal".into(),
            path: dir.path().to_path_buf(),
            ..notes("/")
        };
        assert!(err(add_source(SAMPLE, &folder)).contains("Use journal/**"));

        // Each of these matches a file through the same matcher the index uses
        for (glob, rel) in [
            ("**/*.md", "deep/a.md"),
            ("*.md", "a.md"),
            ("journal/**", "journal/a.md"),
            ("journal\\**", "journal/a.md"),
            ("notes/todo.md", "notes/todo.md"),
        ] {
            let new = NewSource {
                glob: glob.into(),
                ..notes("/home/me/notes")
            };
            let config = parse(&add_source(SAMPLE, &new).unwrap()).unwrap();
            assert!(config.source("notes").unwrap().matches_rel(rel), "{glob:?}");
        }
    }

    #[test]
    fn add_writes_the_link_template() {
        let new = NewSource {
            url_template: Some("obsidian://open?vault=My%20Vault&file={url_value}".into()),
            ..notes("/home/me/My Vault")
        };
        let config = parse(&add_source(SAMPLE, &new).unwrap()).unwrap();
        assert_eq!(
            config.source("notes").unwrap().url_template,
            new.url_template
        );
    }

    #[test]
    fn set_daily_adds_the_table_once_and_keeps_the_owners() {
        let daily = Daily {
            folder: "notes/Journal".into(),
            extra_folders: Vec::new(),
            format: "YYYY-MM-DD.md".into(),
            template: Some("notes/Templates/Daily.md".into()),
        };
        let next = set_daily(MINIMAL, &daily).unwrap().unwrap();
        assert!(next.starts_with(MINIMAL.trim_end()), "{next}");
        assert_eq!(parse(&next).unwrap().daily, daily);

        assert_eq!(set_daily(&next, &Daily::default()).unwrap(), None);
        // The sample has a [daily] table of its own
        assert_eq!(set_daily(SAMPLE, &daily).unwrap(), None);

        let bad = Daily {
            folder: "Journal".into(),
            ..daily
        };
        assert!(set_daily(MINIMAL, &bad).is_err());
    }

    #[test]
    fn remove_undoes_add() {
        let added = add_source(SAMPLE, &notes("/home/me/notes")).unwrap();
        let removed = remove_source(&added, "notes").unwrap();
        assert_eq!(removed.trim_end(), SAMPLE.trim_end());
    }

    #[test]
    fn remove_refuses_the_vault_and_an_unknown_name() {
        assert!(err(remove_source(SAMPLE, "vault")).contains("is the vault"));
        assert!(err(remove_source(SAMPLE, "nope")).contains("The sources are: vault"));
    }

    #[test]
    fn an_inline_sources_array_is_left_for_an_edit_by_hand() {
        let inline = "vault = \"/v\"\ndata_dir = \"/d\"\nsources = [{ name = \"vault\", path = \"/v\", glob = \"**/*.md\", scope = \"global\", read_only = false }]\n";
        assert!(err(add_source(inline, &notes("/home/me/notes"))).contains("by hand"));
    }

    #[test]
    fn the_default_name_comes_from_the_folder() {
        assert_eq!(
            default_name(Path::new("/home/me/My Notes")).unwrap(),
            "my-notes"
        );
        assert_eq!(
            default_name(Path::new("/home/me/.obsidian")).unwrap(),
            "obsidian"
        );
        assert_eq!(default_name(Path::new("/")), None);
    }

    #[test]
    fn write_replaces_the_file_behind_a_symlink() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("real.toml");
        let link = dir.path().join("brain.toml");
        fs::write(&file, "old").unwrap();
        symlink(&file, &link).unwrap();

        write(&link, "new").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "new");
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert!(!dir.path().join("real.toml.tmp").exists());
    }
}
