use std::fmt::{Display, Formatter};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, mpsc};
use std::{error, fmt};

use anyhow::{Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::config::{self, Config, Source};
use crate::store::acl::Access;
use crate::store::catalog::{Snapshot, resolved_dst};
use crate::store::db::{Apply, ApplyCx, ApplyOut, Writer, Written};
use crate::store::errors::{BadQuery, DocMissing, Exists};
use crate::store::index;
use crate::store::sqlite::{Db, open_reader};
use crate::text::fsio::atomic_write;
use crate::text::links::extract_links;
use crate::vault::write::{
    Claimed, Key, Planned, Replayed, WriteDeny, restamp, restore, write_files,
};
use crate::{
    LinkKind, clock, parse,
    read::tree,
    store::catalog,
    text::{frontmatter, section, title},
};

/// The folder deleted notes move to, inside their source
pub const TRASH: &str = ".trash";
/// A folder's template for new notes, hidden so it is not indexed as a note
pub const TEMPLATE: &str = ".template.md";

/// The file changed since the editor loaded it. It carries the file as it is now
#[derive(Debug)]
pub struct Stale {
    pub text: String,
    pub hash: String,
}

impl Display for Stale {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("the file changed since it was loaded")
    }
}

impl error::Error for Stale {}

#[derive(Debug, Clone, Serialize)]
pub struct Loaded {
    pub path: String,
    pub text: String,
    pub hash: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Saved {
    pub path: String,
    pub hash: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Renamed {
    pub path: String,
    /// The notes whose links now point at the new path
    pub relinked: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Trashed {
    pub trash: String,
}

/// A note path the owner may write, `<source>/<rel>`
struct Target {
    source: Source,
    rel: String,
    file: PathBuf,
}

impl Target {
    fn path(&self) -> String {
        format!("{}/{}", self.source.name, self.rel)
    }
}

/// True when the UI offers editing for this doc path to this viewer
pub fn writable(config: &Config, access: &Access, path: &str) -> bool {
    target(config, access, path).is_ok()
}

/// True when the viewer may create notes in this source
pub fn writable_source(config: &Config, access: &Access, name: &str) -> bool {
    access.is_owner() && config.source(name).is_some_and(|source| source.ui_writable)
}

fn target(config: &Config, access: &Access, path: &str) -> Result<Target> {
    if !access.is_owner() {
        return Err(WriteDeny("only the owner writes from the UI").into());
    }

    let (name, rel) = path
        .split_once('/')
        .ok_or_else(|| bad("path has no source"))?;
    let source = config
        .source(name)
        .filter(|source| source.ui_writable)
        .ok_or(WriteDeny("source is not writable from the UI"))?;
    check_rel(rel)?;
    if !source.matches_rel(rel) {
        return Err(bad("path is outside the source glob"));
    }

    Ok(Target {
        file: source.path.join(rel),
        rel: rel.to_string(),
        source: source.clone(),
    })
}

fn check_rel(rel: &str) -> Result<()> {
    if !config::is_note_name(rel) || rel.len() <= 3 {
        return Err(bad("a note name ends in .md"));
    }

    for part in rel.split('/') {
        if part.is_empty() || part.starts_with('.') {
            return Err(bad("a path part is empty or starts with a dot"));
        }

        if part
            .chars()
            .any(|c| c.is_control() || c == '\\' || c == ':')
        {
            return Err(bad("a path part holds a character a note name cannot"));
        }
    }
    Ok(())
}

/// The name of a new note nobody named, its time to the second
pub fn unnamed() -> String {
    clock::now_utc().replace('T', " ").replace([':', 'Z'], "")
}

/// Joins a folder and a typed name into a note path, adding `.md` when it is missing
pub fn note_path(dir: &str, name: &str) -> Result<String> {
    let name = name.trim();
    let name = if config::is_note_name(name) {
        name.to_string()
    } else {
        format!("{name}.md")
    };
    let dir = dir.trim_matches('/');
    if dir.is_empty() {
        return Err(bad("the folder is empty"));
    }

    Ok(format!("{dir}/{name}"))
}

pub fn load(config: &Config, access: &Access, path: &str) -> Result<Loaded> {
    let target = target(config, access, path)?;
    let bytes = read(&target.file)?.ok_or_else(|| missing(path))?;
    Ok(Loaded {
        path: target.path(),
        hash: hash(&bytes),
        text: String::from_utf8(bytes).map_err(|_| bad("the file is not utf-8"))?,
    })
}

/// Writes the note when the file still has the hash the editor loaded, and indexes it
pub fn save(
    config: &Config,
    writer: &Writer,
    access: &Access,
    path: &str,
    text: &str,
    base: &str,
) -> Result<Saved> {
    let target = target(config, access, path)?;
    let bytes = text.as_bytes().to_vec();
    let new_hash = hash(&bytes);
    let file = target.file.clone();
    let base = base.to_string();
    on_writer(
        writer,
        config,
        &target,
        vec![file.clone()],
        None,
        move |_| {
            let current = read(&file)?.ok_or_else(|| missing(&file.display().to_string()))?;
            check_hash(&current, &base)?;
            atomic_write(&file, &bytes)
        },
    )?;
    Ok(Saved {
        path: target.path(),
        hash: new_hash,
    })
}

/// Rewrites a note on the writer when `change` returns new text, and returns the text the file holds after
pub fn change(
    config: &Config,
    writer: &Writer,
    access: &Access,
    path: &str,
    key: Option<&Key>,
    change: impl FnOnce(&str) -> Result<Option<String>> + Send + 'static,
) -> Result<String> {
    let target = target(config, access, path)?;
    let file = target.file.clone();
    let shown = target.path();
    let (tx, rx) = mpsc::channel();
    on_writer(
        writer,
        config,
        &target,
        vec![file.clone()],
        key,
        move |claim| {
            let bytes = read(&file)?.ok_or_else(|| missing(&shown))?;
            let text = String::from_utf8(bytes).map_err(|_| bad("the file is not utf-8"))?;
            let next = change(&text)?;
            if let Some(next) = &next {
                claim.before(&file, Some(text.as_bytes()), next.as_bytes())?;
                atomic_write(&file, next.as_bytes())?;
            }
            let _ = tx.send(next.unwrap_or(text));
            Ok(())
        },
    )?;
    rx.recv().context("writer stopped")
}

#[derive(Debug, Clone, Serialize)]
pub struct BlockId {
    pub id: String,
    /// The file's hash after the write, for the next write from the same page
    pub hash: String,
    /// The wikilink to the block, `[[path#^id]]`
    pub cite: String,
}

/// Gives block `index` of the note a `^id` when it has none, for a copy-link button. The file must
/// still have the hash the page was rendered from, so the index names the block the owner saw
pub fn block_id(
    config: &Config,
    writer: &Writer,
    access: &Access,
    path: &str,
    index: usize,
    base: &str,
) -> Result<BlockId> {
    let base = base.to_string();
    let (tx, rx) = mpsc::channel();
    let text = change(config, writer, access, path, None, move |text| {
        check_hash(text.as_bytes(), &base)?;
        let body = frontmatter::body(text);
        let head = &text[..text.len() - body.len()];
        let fresh = new_block_id(body, index);
        let (body, id) = section::add_id(body, index, &fresh)
            .ok_or_else(|| bad("the note has no block at that index"))?;
        let _ = tx.send(id);
        let next = format!("{head}{body}");
        Ok((next != text).then_some(next))
    })?;
    let id = rx.recv().context("writer stopped")?;
    let bare = path.strip_suffix(".md").unwrap_or(path);
    Ok(BlockId {
        cite: format!("[[{bare}#^{id}]]"),
        id,
        hash: hash(text.as_bytes()),
    })
}

/// Six letters and digits from the body and the block, with no id the note already uses
#[expect(
    clippy::maybe_infinite_iter,
    reason = "a note holds finitely many ids, so a free one turns up"
)]
fn new_block_id(body: &str, index: usize) -> String {
    let taken: Vec<String> = section::blocks(body)
        .into_iter()
        .filter_map(|block| block.id)
        .collect();
    (0u32..)
        .map(|n| {
            let digest = Sha256::digest(format!("{index}:{n}:{body}").as_bytes());
            digest
                .iter()
                .take(6)
                .map(|byte| {
                    char::from(b"abcdefghijklmnopqrstuvwxyz0123456789"[usize::from(*byte) % 36])
                })
                .collect::<String>()
        })
        .find(|id| !taken.contains(id))
        .unwrap_or_default()
}

/// How a new note starts. Without a template it uses its folder's `.template.md`, else a heading
#[derive(Debug, Clone, Default)]
pub struct New<'a> {
    /// `<source>/<path>` of the note to copy
    pub template: Option<&'a str>,
    /// The note's `{{date}}`, today when absent
    pub date: Option<&'a str>,
    /// Frontmatter keys and their values written as YAML
    pub props: Vec<(String, String)>,
}

/// The folder new notes look for templates in, inside each source
pub const TEMPLATES: &str = "templates";

/// Creates a note from a template, then sets its frontmatter props
pub fn create(
    config: &Config,
    writer: &Writer,
    access: &Access,
    path: &str,
    new: &New<'_>,
    key: Option<&Key>,
) -> Result<Saved> {
    let target = target(config, access, path)?;
    let now = clock::now_utc();
    let today: String = now.chars().take(10).collect();
    let vars = Vars {
        title: target
            .file
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("note"),
        date: new.date.unwrap_or(&today),
        today: &today,
        time: &now[11..16],
    };
    let mut text = initial_text(config, &target.file, new.template, &vars)?;
    if !new.props.is_empty() {
        let fields: Vec<(&str, String)> = new
            .props
            .iter()
            .map(|(key, value)| (key.as_str(), value.clone()))
            .collect();
        text = frontmatter::upsert_rendered(&text, &fields);
    }
    let bytes = text.into_bytes();
    let new_hash = hash(&bytes);
    let file = target.file.clone();
    on_writer(
        writer,
        config,
        &target,
        vec![file.clone()],
        key,
        move |claim| {
            if file.exists() {
                return Err(Exists.into());
            }

            claim.before(&file, None, &bytes)?;
            atomic_write(&file, &bytes)
        },
    )?;
    Ok(Saved {
        path: target.path(),
        hash: new_hash,
    })
}

/// Adds `text` as the last lines of a note
pub fn append(
    config: &Config,
    writer: &Writer,
    access: &Access,
    path: &str,
    text: &str,
    key: Option<&Key>,
) -> Result<Saved> {
    let target = target(config, access, path)?;
    let file = target.file.clone();
    let text = text.trim_end().to_string();
    let (tx, rx) = mpsc::channel();
    on_writer(
        writer,
        config,
        &target,
        vec![file.clone()],
        key,
        move |claim| {
            let before = read(&file)?.ok_or_else(|| missing(&file.display().to_string()))?;
            let mut current = before.clone();
            if !current.is_empty() && !current.ends_with(b"\n") {
                current.push(b'\n');
            }
            current.extend_from_slice(text.as_bytes());
            current.push(b'\n');
            claim.before(&file, Some(&before), &current)?;
            atomic_write(&file, &current)?;
            let _ = tx.send(hash(&current));
            Ok(())
        },
    )?;
    Ok(Saved {
        path: target.path(),
        hash: rx.recv().context("writer stopped")?,
    })
}

/// The template notes the viewer may start a note from, `<source>/templates/*.md`
pub fn templates(config: &Config, access: &Access) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for source in &config.sources {
        if !writable_source(config, access, &source.name) {
            continue;
        }

        let dir = format!("{}/{TEMPLATES}", source.name);
        for node in tree::children(config, access, &dir)? {
            if !node.is_dir() {
                out.push(node.path);
            }
        }
    }
    Ok(out)
}

/// The values a template's `{{...}}` marks take
struct Vars<'a> {
    title: &'a str,
    date: &'a str,
    today: &'a str,
    time: &'a str,
}

fn initial_text(
    config: &Config,
    file: &Path,
    template: Option<&str>,
    vars: &Vars<'_>,
) -> Result<String> {
    let bytes = match template {
        Some(path) => Some(
            read(&template_file(config, path)?)?.ok_or_else(|| bad("the template is missing"))?,
        ),
        None => match file.parent() {
            Some(dir) => read(&dir.join(TEMPLATE))?,
            None => None,
        },
    };
    let Some(bytes) = bytes else {
        // A heading would be its title for good, and the first words make a better one
        if title::is_placeholder(vars.title) {
            return Ok(String::new());
        }
        return Ok(format!("# {}\n\n", vars.title));
    };
    Ok(fill(&String::from_utf8_lossy(&bytes), vars))
}

/// Only these four marks are filled, a template runs no code
fn fill(text: &str, vars: &Vars<'_>) -> String {
    text.replace("{{date}}", vars.date)
        .replace("{{today}}", vars.today)
        .replace("{{time}}", vars.time)
        .replace("{{title}}", vars.title)
}

fn template_file(config: &Config, path: &str) -> Result<PathBuf> {
    let (name, rel) = path
        .split_once('/')
        .ok_or_else(|| bad("the template path has no source"))?;
    let source = config
        .source(name)
        .ok_or_else(|| bad("the template's source is unknown"))?;
    check_rel(rel)?;
    Ok(source.path.join(rel))
}

/// Moves a note and rewrites the links to it in the notes of the same source
pub fn rename(
    config: &Config,
    writer: &Writer,
    access: &Access,
    from: &str,
    to: &str,
    base: Option<&str>,
) -> Result<Renamed> {
    rename_with(config, writer, access, (from, to), base, &|| {})
}

/// `after_read` runs once the linking notes are read and before the writer changes a file
fn rename_with(
    config: &Config,
    writer: &Writer,
    access: &Access,
    (from, to): (&str, &str),
    base: Option<&str>,
    after_read: &dyn Fn(),
) -> Result<Renamed> {
    let old = target(config, access, from)?;
    let new = target(config, access, to)?;
    if old.source.name != new.source.name {
        return Err(bad("a note moves inside its own source"));
    }

    if old.rel == new.rel {
        return Err(bad("the new path is the old path"));
    }

    let current = read(&old.file)?.ok_or_else(|| missing(from))?;
    if let Some(base) = base {
        check_hash(&current, base)?;
    }

    let edits = relink(config, &old, &new, &String::from_utf8_lossy(&current))?;
    let relinked: Vec<String> = edits.iter().map(|edit| edit.path.clone()).collect();
    let mut planned = Vec::new();
    let mut linkers = Vec::new();
    for edit in edits {
        linkers.push((edit.file.clone(), edit.before));
        planned.push(Planned {
            path: edit.file,
            bytes: Some(edit.after.into_bytes()),
        });
    }
    let (from_file, to_file) = (old.file.clone(), new.file.clone());
    let mut files = vec![from_file.clone(), to_file.clone()];
    files.extend(planned.iter().map(|plan| plan.path.clone()));
    after_read();
    on_writer(writer, config, &old, files, None, move |_| {
        if to_file.exists() {
            return Err(Exists.into());
        }

        if read(&from_file)?.is_none_or(|now| now != current) {
            return Err(stale(&from_file)?.into());
        }

        // The linking notes were read before this job waited for the writer
        for (file, before) in &linkers {
            if read(file)?.as_ref() != Some(before) {
                return Err(stale(file)?.into());
            }
        }

        let saved = write_files(&planned)?;
        if let Err(err) = move_file(&from_file, &to_file) {
            restore(&saved);
            return Err(err);
        }

        Ok(())
    })?;
    Ok(Renamed {
        path: new.path(),
        relinked,
    })
}

/// Moves a note to `.trash/` in its source. A taken name there gets a number
pub fn delete(
    config: &Config,
    writer: &Writer,
    access: &Access,
    path: &str,
    base: Option<&str>,
) -> Result<Trashed> {
    let target = target(config, access, path)?;
    let trash = free_trash_rel(&target.source.path, &target.rel);
    let (file, dest) = (target.file.clone(), target.source.path.join(&trash));
    let base = base.map(str::to_string);
    on_writer(
        writer,
        config,
        &target,
        vec![file.clone()],
        None,
        move |_| {
            let current = read(&file)?.ok_or_else(|| missing(&file.display().to_string()))?;
            if let Some(base) = &base {
                check_hash(&current, base)?;
            }

            move_file(&file, &dest)
        },
    )?;
    Ok(Trashed {
        trash: format!("{}/{trash}", target.source.name),
    })
}

#[expect(
    clippy::maybe_infinite_iter,
    reason = "the trash holds finitely many files, so a free name turns up"
)]
fn free_trash_rel(root: &Path, rel: &str) -> String {
    let first = format!("{TRASH}/{rel}");
    if !root.join(&first).exists() {
        return first;
    }

    let stem = first.trim_end_matches(".md");
    (2..)
        .map(|n| format!("{stem}-{n}.md"))
        .find(|candidate| !root.join(candidate).exists())
        .unwrap_or(first)
}

/// A note whose links a rename rewrites
struct Relink {
    path: String,
    file: PathBuf,
    before: Vec<u8>,
    after: String,
}

/// Each note in the source that links to `old`, with its text pointing at `new`
fn relink(config: &Config, old: &Target, new: &Target, old_text: &str) -> Result<Vec<Relink>> {
    let Some((db, id)) = doc_id(config, &old.path())? else {
        return Ok(Vec::new());
    };
    let snapshot = catalog::get(config)?;
    let name = parse(&old.file, old_text).name;
    let prefix = format!("{}/", old.source.name);
    let mut out = Vec::new();
    for linker in linkers(config, &resolved_dst(db, id))? {
        let Some(rel) = linker.strip_prefix(&prefix) else {
            continue;
        };
        if rel == old.rel {
            continue;
        }

        let file = old.source.path.join(rel);
        let Some(bytes) = read(&file)? else {
            continue;
        };
        // The row is from before the file stopped being text, and a rewrite would damage its bytes
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let rewritten = rewrite_links(
            &text,
            &linker,
            rel,
            (db, id),
            &snapshot,
            &new.rel,
            name.as_deref(),
        );
        if rewritten != text {
            out.push(Relink {
                path: linker,
                file,
                after: restamp(&text, rewritten),
                before: text.into_bytes(),
            });
        }
    }
    Ok(out)
}

fn rewrite_links(
    text: &str,
    linker: &str,
    linker_rel: &str,
    doc: (Db, i64),
    snapshot: &Snapshot,
    new_rel: &str,
    name: Option<&str>,
) -> String {
    let mut out = text.to_string();
    for link in extract_links(text) {
        if snapshot.resolve_from(linker, &link.target, link.kind) != Some(doc) {
            continue;
        }

        let (base, fragment) = match link.target.split_once('#') {
            Some((base, fragment)) => (base, format!("#{fragment}")),
            None => (link.target.as_str(), String::new()),
        };
        match link.kind {
            LinkKind::Wiki => {
                // A link by the note's frontmatter name still resolves after the move
                if name.is_some_and(|name| name == base.trim_end_matches(".md")) {
                    continue;
                }

                let bare = new_rel.trim_end_matches(".md");
                let mut next = if base.contains('/') {
                    bare.to_string()
                } else {
                    bare.rsplit('/').next().unwrap_or(bare).to_string()
                };
                if config::is_note_name(base) {
                    next.push_str(".md");
                }
                next.push_str(&fragment);
                out = replace_wiki(&out, &link.target, &next);
            }
            LinkKind::Markdown => {
                let next = format!("{}{fragment}", relative(linker_rel, new_rel));
                out = replace_markdown(&out, &link.target, &next);
            }
        }
    }
    out
}

fn replace_wiki(text: &str, target: &str, next: &str) -> String {
    let needle = format!("[[{target}");
    replace_followed(text, &needle, &format!("[[{next}"), &[']', '|', ' '])
}

fn replace_markdown(text: &str, target: &str, next: &str) -> String {
    let plain = replace_followed(
        text,
        &format!("]({target}"),
        &format!("]({next}"),
        &[')', ' ', '\t'],
    );
    replace_followed(
        &plain,
        &format!("](<{target}>"),
        &format!("](<{next}>"),
        &[')', ' ', '\t'],
    )
}

/// Replaces `needle` only where the next character ends the link target
fn replace_followed(text: &str, needle: &str, with: &str, ends: &[char]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(needle) {
        let after = &rest[at + needle.len()..];
        out.push_str(&rest[..at]);
        if after.chars().next().is_some_and(|c| ends.contains(&c)) {
            out.push_str(with);
        } else {
            out.push_str(needle);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// The path from the folder of `from` to `to`, both relative to one source root
fn relative(from: &str, to: &str) -> String {
    let from_dir: Vec<&str> = from
        .split('/')
        .collect::<Vec<_>>()
        .split_last()
        .map_or(Vec::new(), |(_, dir)| dir.to_vec());
    let to_parts: Vec<&str> = to.split('/').collect();
    let common = from_dir
        .iter()
        .zip(&to_parts)
        .take_while(|(a, b)| a == b)
        .count();
    let mut parts: Vec<&str> = vec![".."; from_dir.len() - common];
    parts.extend(&to_parts[common..]);
    parts.join("/").replace(' ', "%20")
}

fn doc_id(config: &Config, path: &str) -> Result<Option<(Db, i64)>> {
    for (db, file) in [
        (Db::Index, config.index_db()),
        (Db::Personal, config.personal_db()),
    ] {
        let conn = open_reader(&file)?;
        let id = conn
            .query_row("SELECT id FROM docs WHERE path = ?1", [path], |row| {
                row.get(0)
            })
            .ok();
        if let Some(id) = id {
            return Ok(Some((db, id)));
        }
    }
    Ok(None)
}

fn linkers(config: &Config, dst: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for file in [config.index_db(), config.personal_db()] {
        let conn = open_reader(&file)?;
        let mut stmt = conn.prepare(
            "SELECT d.path FROM links l JOIN docs d ON d.id = l.src WHERE l.dst = ?1 ORDER BY d.path",
        )?;
        for path in stmt.query_map([dst], |row| row.get::<_, String>(0))? {
            out.push(path?);
        }
    }
    Ok(out)
}

fn move_file(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    fs::rename(from, to).with_context(|| format!("move {} to {}", from.display(), to.display()))?;
    for dir in [from.parent(), to.parent()].into_iter().flatten() {
        if let Ok(dir) = File::open(dir) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

fn check_hash(current: &[u8], base: &str) -> Result<()> {
    if hash(current) == base {
        return Ok(());
    }

    Err(Stale {
        text: String::from_utf8_lossy(current).into_owned(),
        hash: hash(current),
    }
    .into())
}

fn stale(file: &Path) -> Result<Stale> {
    let current = read(file)?.unwrap_or_default();
    Ok(Stale {
        text: String::from_utf8_lossy(&current).into_owned(),
        hash: hash(&current),
    })
}

fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("read {}", path.display())),
    }
}

pub fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn missing(path: &str) -> anyhow::Error {
    DocMissing(path.to_string()).into()
}

fn bad(why: &str) -> anyhow::Error {
    BadQuery(why.to_string()).into()
}

/// Runs a file change on the writer thread, so it never races another write, and indexes `files`
/// in the same job. With a key the job runs only when no earlier write holds it
fn on_writer(
    writer: &Writer,
    config: &Config,
    target: &Target,
    files: Vec<PathBuf>,
    key: Option<&Key>,
    work: impl FnOnce(&Claim<'_>) -> Result<()> + Send + 'static,
) -> Result<()> {
    writer.apply(Box::new(FileJob {
        work: Mutex::new(Some(Box::new(work))),
        source: target.source.clone(),
        files,
        key: key.cloned(),
        vault: target.source.path.starts_with(&config.vault),
    }))?;
    Ok(())
}

type Work = Box<dyn FnOnce(&Claim<'_>) -> Result<()> + Send>;

/// The job's key, which the work claims with its change right before it renames the file
struct Claim<'a> {
    key: Option<&'a Key>,
    index: &'a rusqlite::Connection,
}

impl Claim<'_> {
    fn before(&self, file: &Path, old: Option<&[u8]>, new: &[u8]) -> Result<()> {
        match self.key {
            Some(key) => key.claim(self.index, &Claimed::new(file, old, new)),
            None => Ok(()),
        }
    }
}

struct FileJob {
    work: Mutex<Option<Work>>,
    source: Source,
    /// The files the work changes, the only ones the job indexes
    files: Vec<PathBuf>,
    key: Option<Key>,
    /// A file in the vault marks it for the vault's git commit
    vault: bool,
}

impl FileJob {
    fn run(&self, cx: &ApplyCx<'_>, work: Work) -> Result<Vec<(Db, i64)>> {
        if let Some(key) = &self.key
            && key.taken(cx.index)?
        {
            return Err(Replayed.into());
        }

        // The work claims the key before the file changes, so a replay after a crash never writes twice
        let claim = Claim {
            key: self.key.as_ref(),
            index: cx.index,
        };
        if let Err(err) = work(&claim) {
            if let Some(key) = &self.key {
                key.release(cx.index);
            }
            return Err(err);
        }

        match index::index_now(cx, &self.source, &self.files) {
            Ok(embeds) => Ok(embeds),
            // The file is written, so the next ingest brings the index up to date
            Err(err) => {
                eprintln!("index {}: {err:#}", self.source.name);
                Ok(Vec::new())
            }
        }
    }
}

impl Apply for FileJob {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        let work = self
            .work
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
        let out = match work {
            Some(work) => self.run(cx, work),
            None => Err(anyhow::anyhow!("file job ran twice")),
        };
        let ok = out.is_ok();
        let (result, embeds) = match out {
            Ok(embeds) => (
                Ok(Written {
                    id: String::new(),
                    path: String::new(),
                    rev: 0,
                    status: String::new(),
                    scope: String::new(),
                    project: None,
                    superseded: Vec::new(),
                }),
                embeds,
            ),
            Err(err) => (Err(err), Vec::new()),
        };
        ApplyOut {
            result,
            embeds,
            changed: ok && self.vault,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::sqlite::open_reader;
    use crate::vault::write::LOST;
    use crate::{config, upkeep::ingest, vault::write};

    /// A writable source of `count` notes, indexed, with its root
    fn notes_tree(count: usize) -> (tempfile::TempDir, Config, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let (vault, notes, data) = (
            dir.path().join("vault"),
            dir.path().join("notes"),
            dir.path().join("data"),
        );
        for folder in [vault.clone(), notes.join("n"), data.clone()] {
            fs::create_dir_all(folder).unwrap();
        }
        for n in 0..count {
            fs::write(
                notes.join(format!("n/{n:04}.md")),
                format!("# Note {n}\n\nbody {n}\n"),
            )
            .unwrap();
        }
        let config = config::parse(&format!(
            r#"
            vault = "{vault}"
            data_dir = "{data}"
            [[sources]]
            name = "notes"
            path = "{notes}"
            glob = "**/*.md"
            scope = "personal"
            read_only = true
            ui_writable = true
            "#,
            vault = vault.display(),
            notes = notes.display(),
            data = data.display(),
        ))
        .unwrap();
        ingest::run(&config).unwrap();
        (dir, config, notes)
    }

    fn links_of(config: &Config, path: &str) -> Vec<String> {
        let conn = open_reader(&config.personal_db()).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT l.dst FROM links l JOIN docs d ON d.id = l.src WHERE d.path = ?1 ORDER BY l.dst",
            )
            .unwrap();
        stmt.query_map([path], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn id_of(config: &Config, path: &str) -> i64 {
        let conn = open_reader(&config.personal_db()).unwrap();
        conn.query_row("SELECT id FROM docs WHERE path = ?1", [path], |row| {
            row.get(0)
        })
        .unwrap()
    }

    #[test]
    fn a_save_indexes_only_its_note_in_one_writer_job() {
        let (_dir, config, notes) = notes_tree(2000);
        let writer = Writer::open(&config).unwrap();
        let all = Access::all();
        let path = "notes/n/0007.md";
        let loaded = load(&config, &all, path).unwrap();
        let (commands, prepared) = (writer.commands(), index::tests::prepared(&notes));
        save(
            &config,
            &writer,
            &all,
            path,
            "# Seven\n\nfreshword, see [[0008]] and [[later]]\n",
            &loaded.hash,
        )
        .unwrap();
        assert_eq!(writer.commands() - commands, 1);
        assert_eq!(index::tests::prepared(&notes) - prepared, 1);

        let conn = open_reader(&config.personal_db()).unwrap();
        let found: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chunks c JOIN docs d ON d.id = c.doc_id
                 WHERE d.path = ?1 AND c.text LIKE '%freshword%'",
                [path],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(found, 1);
        let eight = resolved_dst(Db::Personal, id_of(&config, "notes/n/0008.md"));
        let mut want = vec![eight.clone(), "broken:later".to_string()];
        want.sort();
        assert_eq!(links_of(&config, path), want);

        // A new note answers the broken link to it, still in one job
        let commands = writer.commands();
        create(
            &config,
            &writer,
            &all,
            "notes/later.md",
            &New::default(),
            None,
        )
        .unwrap();
        assert_eq!(writer.commands() - commands, 1);
        let later = resolved_dst(Db::Personal, id_of(&config, "notes/later.md"));
        let mut want = vec![eight, later];
        want.sort();
        assert_eq!(links_of(&config, path), want);
        assert_eq!(index::tests::prepared(&notes) - prepared, 2);
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Crash {
        BeforeRename,
        AfterRename,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Start {
        Empty,
        WithTheLine,
    }

    /// Crashes a keyed append after its claim, appends another line, and replays it after the window
    fn crash_and_replay(crash: Crash, start: Start) -> (String, String) {
        let (_dir, config, notes) = notes_tree(1);
        let (all, path, file) = (Access::all(), "notes/n/0000.md", notes.join("n/0000.md"));
        if start == Start::WithTheLine {
            let writer = Writer::open(&config).unwrap();
            append(&config, &writer, &all, path, "- only once", None).unwrap();
        }
        let replay = |writer: &Writer| {
            write::once(
                &config,
                writer,
                "owner",
                Some("crash-1"),
                "note_append",
                |key| {
                    let saved = append(&config, writer, &all, path, "- only once", key)?;
                    Ok(serde_json::to_string(&saved)?)
                },
            )
        };

        // The writer dies after the claim, before or after the rename, and before the index commit
        let writer = Writer::open(&config).unwrap();
        let target = target(&config, &all, path).unwrap();
        let crashed = write::once(
            &config,
            &writer,
            "owner",
            Some("crash-1"),
            "note_append",
            |key| {
                let file = file.clone();
                on_writer(
                    &writer,
                    &config,
                    &target,
                    vec![file.clone()],
                    key,
                    move |claim| {
                        let before = fs::read_to_string(&file)?;
                        let after = format!("{before}- only once\n");
                        claim.before(&file, Some(before.as_bytes()), after.as_bytes())?;
                        if crash == Crash::AfterRename {
                            atomic_write(&file, after.as_bytes())?;
                        }
                        panic!("crash after the claim");
                    },
                )?;
                Ok(String::new())
            },
        );
        assert!(crashed.is_err());
        drop(writer);

        let writer = Writer::open(&config).unwrap();
        append(&config, &writer, &all, path, "- a later line", None).unwrap();
        let index = rusqlite::Connection::open(config.index_db()).unwrap();
        index
            .execute(
                "UPDATE idempotency SET created = datetime('now', '-11 minutes')",
                [],
            )
            .unwrap();
        let answer = replay(&writer).unwrap();
        assert_eq!(replay(&writer).unwrap(), answer);
        (answer, fs::read_to_string(&file).unwrap())
    }

    #[test]
    fn a_keyed_append_that_crashed_after_its_file_write_never_appends_twice() {
        let (answer, text) = crash_and_replay(Crash::AfterRename, Start::Empty);
        assert_eq!(answer, LOST);
        assert_eq!(text.matches("- only once").count(), 1, "{text}");
    }

    #[test]
    fn a_keyed_append_that_crashed_before_its_file_write_lands_on_replay() {
        let (answer, text) = crash_and_replay(Crash::BeforeRename, Start::Empty);
        assert_ne!(answer, LOST);
        assert!(answer.contains("notes/n/0000.md"), "{answer}");
        assert_eq!(text.matches("- only once").count(), 1, "{text}");
        assert!(text.ends_with("- a later line\n- only once\n"), "{text}");
    }

    #[test]
    fn a_keyed_append_of_a_line_the_note_already_has_lands_on_replay_after_a_crash() {
        let (answer, text) = crash_and_replay(Crash::BeforeRename, Start::WithTheLine);
        assert_ne!(answer, LOST);
        assert_eq!(text.matches("- only once").count(), 2, "{text}");
        assert!(text.ends_with("- a later line\n- only once\n"), "{text}");
    }

    #[test]
    fn a_keyed_create_that_landed_and_was_patched_answers_success_on_replay() {
        let (_dir, config, notes) = notes_tree(0);
        let (all, path, file) = (Access::all(), "notes/plan.md", notes.join("plan.md"));
        let create_once = |writer: &Writer| {
            write::once(
                &config,
                writer,
                "owner",
                Some("crash-c"),
                "note_create",
                |key| {
                    let saved = create(&config, writer, &all, path, &New::default(), key)?;
                    Ok(serde_json::to_string(&saved)?)
                },
            )
        };

        // The note is renamed into place and the writer dies before the key stores its result
        let writer = Writer::open(&config).unwrap();
        let target = target(&config, &all, path).unwrap();
        let crashed = write::once(
            &config,
            &writer,
            "owner",
            Some("crash-c"),
            "note_create",
            |key| {
                let file = file.clone();
                on_writer(
                    &writer,
                    &config,
                    &target,
                    vec![file.clone()],
                    key,
                    move |claim| {
                        let bytes = b"# Plan\n\nfirst\nmiddle\nlast\n";
                        claim.before(&file, None, bytes)?;
                        atomic_write(&file, bytes)?;
                        panic!("crash after the rename");
                    },
                )?;
                Ok(String::new())
            },
        );
        assert!(crashed.is_err());
        drop(writer);

        fs::write(&file, "# Plan\n\nfirst\nchanged\nlast\n").unwrap();
        let writer = Writer::open(&config).unwrap();
        let index = rusqlite::Connection::open(config.index_db()).unwrap();
        index
            .execute(
                "UPDATE idempotency SET created = datetime('now', '-11 minutes')",
                [],
            )
            .unwrap();
        assert_eq!(create_once(&writer).unwrap(), LOST);
        assert_eq!(create_once(&writer).unwrap(), LOST);
        assert!(fs::read_to_string(&file).unwrap().contains("changed"));
    }

    #[test]
    fn a_rename_never_writes_over_a_linking_note_that_changed_since_it_was_read() {
        let (_dir, config, notes) = notes_tree(1);
        let linker = notes.join("linker.md");
        fs::write(&linker, "# Linker\n\nSee [[n/0000]]\n").unwrap();
        ingest::run(&config).unwrap();
        let writer = Writer::open(&config).unwrap();
        let edited = "# Linker\n\nSee [[n/0000]]\n\nThe owner added this\n";
        let run = |after_read: &dyn Fn()| {
            let names = ("notes/n/0000.md", "notes/n/moved.md");
            rename_with(&config, &writer, &Access::all(), names, None, after_read)
        };

        let err = run(&|| fs::write(&linker, edited).unwrap()).unwrap_err();
        assert_eq!(err.downcast_ref::<Stale>().unwrap().text, edited);
        assert_eq!(fs::read_to_string(&linker).unwrap(), edited);
        assert!(notes.join("n/0000.md").exists());

        assert_eq!(run(&|| {}).unwrap().relinked, ["notes/linker.md"]);
        let text = fs::read_to_string(&linker).unwrap();
        assert_eq!(text, edited.replace("n/0000", "n/moved"));
    }

    #[test]
    fn a_rename_keeps_the_mark_of_a_handoff_it_relinks() {
        let (_dir, config, notes) = notes_tree(1);
        let linker = notes.join("handoff.md");
        let marked = |body: &str| {
            let hash = &write::sha256_hex(body.as_bytes())[..16];
            format!("---\nhandoff_hash: sha256-{hash}\n---\n\n{body}\n")
        };
        fs::write(&linker, marked("See [[n/0000]]")).unwrap();
        ingest::run(&config).unwrap();
        let writer = Writer::open(&config).unwrap();
        let names = ("notes/n/0000.md", "notes/n/moved.md");
        rename(&config, &writer, &Access::all(), names.0, names.1, None).unwrap();
        let text = fs::read_to_string(&linker).unwrap();
        assert_eq!(text, marked("See [[n/moved]]"));
    }
    #[test]
    fn a_rename_leaves_a_linking_note_that_is_no_longer_text() {
        let (_dir, config, notes) = notes_tree(1);
        let linker = notes.join("linker.md");
        fs::write(&linker, "See [[n/0000]]\n").unwrap();
        ingest::run(&config).unwrap();
        let bytes = b"See [[n/0000]] in the caf\xe9\n";
        fs::write(&linker, bytes).unwrap();
        let writer = Writer::open(&config).unwrap();
        let names = ("notes/n/0000.md", "notes/n/moved.md");
        rename(&config, &writer, &Access::all(), names.0, names.1, None).unwrap();
        assert_eq!(fs::read(&linker).unwrap(), bytes);
    }
}
