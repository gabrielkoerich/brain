use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::{process, str};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};

use crate::config::{Config, Scope};
use crate::ml::extract;
use crate::store::acl::Access;
use crate::store::db::Writer;
use crate::store::index::keep_in_inbox;
use crate::text::frontmatter::{
    Frontmatter, split_and_parse, split_raw, upsert_fields, upsert_rendered, yaml_list, yaml_scalar,
};
use crate::text::marks::REVIEW_TYPE;
use crate::text::title::{day_of, is_placeholder};
use crate::upkeep::consolidate::MERGE_TYPES;
use crate::vault::label::{self, NEIGHBORS, UNSORTED};
use crate::{
    clock,
    ml::{audio, image},
    text::redact,
};

/// `labeled_by` of an upload that names some of its labels
const UPLOAD: &str = "upload";
/// Fields that speak for brain, the owner or another writer. A `source` that is a web link stays
const WITHHELD: [&str; 7] = [
    "agent",
    "labeled_by",
    "metadata",
    "pinned",
    "source",
    "status",
    "supersedes",
];
/// Types that brain reads as its own records, so an upload gets its type from its text instead
const RESERVED_TYPES: [&str; 4] = ["handoff", "learning-entry", "session", REVIEW_TYPE];
/// The folders of `inbox/` that hold what clients other than the owner sent. An older brain leaves them alone
pub(crate) const UPLOADS: [(&str, Sender); 2] = [
    (".uploads", Sender::Client),
    (".uploads-reader", Sender::Reader),
];

/// Who put a file in the inbox. The folder says it, so one rename lands the file with its sender
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sender {
    Owner,
    /// A client that reads no private note
    Client,
    /// A client that reads some private notes
    Reader,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Stats {
    pub moved: usize,
    pub extracted: usize,
    pub kept: usize,
    pub left: usize,
}

/// Where one dropped file went, for the `labeled-<date>.md` report
struct Filed {
    rel: String,
    topic: String,
    scope: String,
    confidence: f64,
    dest: String,
    review: bool,
}

/// True when the inbox holds a file the drain would move, so the caller can index first and
/// give the labeler neighbors
pub(crate) fn pending(config: &Config) -> Result<bool> {
    let inbox = config.vault.join("inbox");
    if !inbox.is_dir() {
        return Ok(false);
    }

    Ok(drops(&inbox)?
        .iter()
        .any(|(from, rel, _)| *from != Sender::Owner || !keep_in_inbox(rel)))
}

/// Every file that waits with who sent it and its path in the folder of its sender, the owner's first
fn drops(inbox: &Path) -> Result<Vec<(Sender, String, PathBuf)>> {
    let mut out = Vec::new();
    for (folder, from) in [("", Sender::Owner)].into_iter().chain(UPLOADS) {
        let root = inbox.join(folder);
        if !root.is_dir() {
            continue;
        }

        let mut files = collect(&root)?;
        files.sort();
        out.extend(
            files
                .into_iter()
                .map(|file| (from, rel_to(&root, &file), file)),
        );
    }
    Ok(out)
}

/// `writer` embeds each document for the vector pass. Without it the labeler uses keywords
pub(crate) fn drain(config: &Config, writer: Option<&Writer>) -> Result<Stats> {
    drain_with(config, writer).map(|(stats, _)| stats)
}

/// Drains like `drain` and returns the files it wrote, so a watched pass indexes only those
pub(crate) fn drain_filed(config: &Config, writer: Option<&Writer>) -> Result<Vec<PathBuf>> {
    let (_, filed) = drain_with(config, writer)?;
    let mut paths: Vec<PathBuf> = filed
        .iter()
        .map(|done| config.vault.join(&done.dest))
        .collect();
    if !filed.is_empty() {
        paths.push(config.vault.join("inbox"));
    }
    Ok(paths)
}

fn drain_with(config: &Config, writer: Option<&Writer>) -> Result<(Stats, Vec<Filed>)> {
    let inbox = config.vault.join("inbox");
    if !inbox.is_dir() {
        return Ok((Stats::default(), Vec::new()));
    }

    let mut stats = Stats::default();
    let mut filed = Vec::new();
    for (from, rel, file) in drops(&inbox)? {
        if from == Sender::Owner && keep_in_inbox(&rel) {
            stats.kept += 1;
            continue;
        }
        if unsafe_rel(&rel) {
            eprintln!("skip inbox {}: unsafe path", file.display());
            stats.left += 1;
            continue;
        }
        if is_markdown(&file) {
            // A note that cannot take a scope waits in inbox, or the vault source would make it global
            match ingest_markdown(config, writer, &file, &rel, from) {
                Ok(done) => {
                    filed.push(done);
                    stats.moved += 1;
                }
                Err(err) => {
                    eprintln!("skip inbox {}: {err:#}", file.display());
                    stats.left += 1;
                }
            }
            continue;
        }
        if extract::kind(&file).is_none() && !audio::is_audio(&file) && !image::is_image(&file) {
            stats.left += 1;
            continue;
        }
        // One unreadable file leaves itself in inbox, it never stops the drain
        match ingest_extracted(config, writer, &file, &rel, from) {
            Ok(done) => {
                filed.push(done);
                stats.extracted += 1;
            }
            Err(err) => {
                eprintln!("skip inbox {}: {err:#}", file.display());
                stats.left += 1;
            }
        }
    }
    remove_empty_dirs(&inbox, &inbox)?;
    write_report(&inbox, &filed)?;
    Ok((stats, filed))
}

/// A name from the network may hold `%XX` escapes. Anything that could leave `inbox/` is refused
pub(crate) fn safe_name(raw: &str) -> Option<String> {
    let name = percent_decode(raw)?;
    let bad = name.is_empty()
        || name.len() > 200
        || name.starts_with('.')
        || name.contains("..")
        || name
            .chars()
            .any(|c| c == '/' || c == '\\' || c.is_control());
    if bad { None } else { Some(name) }
}

fn percent_decode(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = raw.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Write an uploaded file to `vault/inbox/` and return the stored name.
/// The same bytes under the same name are stored once, other bytes get a `-2` suffix.
/// The filing runs as brain, so what `access` may not write is taken out here
pub(crate) fn store_upload(
    config: &Config,
    access: &Access,
    name: &str,
    bytes: &[u8],
) -> Result<String> {
    // Apart from the lock of the owner's drops, which the writer takes for a capture
    static CLIENTS: Mutex<()> = Mutex::new(());
    let name = safe_name(name).context("unsafe file name")?;
    if access.is_owner() {
        return store_upload_claimed(config, &name, bytes, |_| Ok(()));
    }

    let from = if access.opens_personal() {
        Sender::Reader
    } else {
        Sender::Client
    };
    let folder = UPLOADS.iter().find(|(_, who)| *who == from);
    let folder = folder.context("no folder for an upload")?.0;
    let root = config.vault.join("inbox").join(folder);
    let cleaned = if is_markdown(Path::new(&name)) {
        str::from_utf8(bytes).ok().map(|text| clean(access, text))
    } else {
        None
    };
    let bytes = cleaned.as_deref().map_or(bytes, str::as_bytes);
    store_in(&CLIENTS, &root, &name, bytes, |_| Ok(()))
}

/// The text of an upload with the fields its caller may write. Read redacted, as the index reads it
fn clean(access: &Access, text: &str) -> String {
    let text = redact::redact(text).text;
    let (fm, body) = split_and_parse(&text);
    if fm.warning.is_some() {
        return as_body(fm.scope.as_deref(), &text);
    }

    if split_raw(&text).is_none() {
        return text;
    }

    let mut map = fm.mapping;
    let web = |value: &Value| {
        value
            .as_str()
            .is_some_and(|url| url.starts_with("https://") || url.starts_with("http://"))
    };
    map.retain(|key, value| !WITHHELD.contains(&key.as_str()) || (key == "source" && web(value)));
    // A value written with YAML escapes shows its secret only now, and nothing may change after the checks
    let mut map = redacted(map);
    // Read again as it is written, since a key with a YAML tag is a plain one from here on
    let fm = split_and_parse(&render(&map, "")).0;
    let named = fm.scope.as_deref().and_then(Scope::parse_name);
    let mut scope = named.unwrap_or(Scope::Personal);
    let mut project = fm.project.as_deref();
    let allowed = access.allows_write(scope.as_str(), project);
    // The context of a project shows any note that names it, so each needs its grant too
    if !allowed || !access.allows_write("project", project) {
        map.remove("project");
        project = None;
    }
    if !allowed && matches!(scope, Scope::Global | Scope::Project) {
        scope = Scope::Personal;
        map.insert("scope".into(), scope.as_str().into());
    }
    if named.is_none() || !access.allows_admin(scope.as_str(), project) {
        map.remove("always");
    }

    // The labels choose between the two private scopes when the note names none
    let writes = |scope: Scope| access.allows_write(scope.as_str(), project);
    let own_place = writes(scope) && (named.is_some() || writes(Scope::Finance));
    if !own_place {
        map.remove("name");
    }
    let kind = fm.doc_type.unwrap_or_default().trim().to_lowercase();
    // A merge keeps the newest note, so an upload never joins one where its sender may not write
    if RESERVED_TYPES.contains(&kind.as_str())
        || (!own_place && MERGE_TYPES.contains(&kind.as_str()))
    {
        map.remove("type");
    }
    render(&map, &body)
}

fn redacted(map: Map<String, Value>) -> Map<String, Value> {
    fn value(held: Value) -> Value {
        match held {
            Value::String(text) => redact::redact(&text).text.into(),
            Value::Array(items) => items.into_iter().map(value).collect(),
            Value::Object(map) => redacted(map).into(),
            other => other,
        }
    }
    map.into_iter()
        .map(|(key, held)| (redact::redact(&key).text, value(held)))
        .collect()
}

/// One line for each field, so a later write that replaces a line leaves no rest of the old value
fn render(map: &Map<String, Value>, body: &str) -> String {
    let mut out = String::from("---\n");
    for (key, value) in map {
        let plain = yaml_scalar(key) == *key;
        let key = if plain {
            key.clone()
        } else {
            Value::from(key.as_str()).to_string()
        };
        let _ = writeln!(out, "{key}: {value}");
    }
    out.push_str("---\n\n");
    out.push_str(body);
    out
}

/// A private note with all of `text` as its body, so a block in it sets no field
fn as_body(named: Option<&str>, text: &str) -> String {
    let named = named.unwrap_or_default().to_lowercase();
    let scope = if named.contains("finance") {
        "finance"
    } else {
        "personal"
    };
    format!("---\nscope: {scope}\n---\n\n{text}")
}

/// Stores an upload under a name `safe_name` gave or that needs no check, and runs `claim` with its
/// file right before the write
pub(crate) fn store_upload_claimed(
    config: &Config,
    name: &str,
    bytes: &[u8],
    claim: impl FnOnce(&Path) -> Result<()>,
) -> Result<String> {
    static OWNER: Mutex<()> = Mutex::new(());
    store_in(&OWNER, &config.vault.join("inbox"), name, bytes, claim)
}

/// `one` lets one caller in at a time, since two of one name would pick one path and mix in one
/// temporary file
fn store_in(
    one: &Mutex<()>,
    root: &Path,
    name: &str,
    bytes: &[u8],
    claim: impl FnOnce(&Path) -> Result<()>,
) -> Result<String> {
    let _one = one.lock().unwrap_or_else(PoisonError::into_inner);
    let dest = unique_path(root, name, bytes)?;
    if !dest.exists() {
        claim(&dest)?;
        atomic_write(&dest, bytes)?;
    }
    Ok(rel_to(root, &dest))
}

fn ingest_markdown(
    config: &Config,
    writer: Option<&Writer>,
    file: &Path,
    rel: &str,
    from: Sender,
) -> Result<Filed> {
    let bytes = fs::read(file).with_context(|| format!("read {}", file.display()))?;
    let text = match str::from_utf8(&bytes) {
        Ok(text) => checked(text, from)?,
        Err(_) if from != Sender::Owner => as_body(None, &String::from_utf8_lossy(&bytes)),
        Err(err) => return Err(err).context("not utf-8"),
    };
    let attach_dest = write_unique(&config.vault.join("attachments"), rel, &bytes)?;
    let attach_rel = rel_to(&config.vault, &attach_dest);
    let done = file_doc(config, writer, rel, rel, &text, &attach_rel, from)?;
    fs::remove_file(file).with_context(|| format!("remove {}", file.display()))?;
    Ok(done)
}

/**
 * The extracted note keeps the original extension and gains `.md`, so
 * `report.docx` becomes `docs/<topic>/report.docx.md` and the original `attachments/report.docx`.
 * Dropping the extension instead would collide a report sent as both docx and
 * xlsx into one name plus a `-2` suffix, losing which note came from which file
 **/
fn ingest_extracted(
    config: &Config,
    writer: Option<&Writer>,
    file: &Path,
    rel: &str,
    from: Sender,
) -> Result<Filed> {
    let bytes = fs::read(file).with_context(|| format!("read {}", file.display()))?;
    // A caption needs Ollama, so a failed image waits in inbox for the next ingest
    let described = if image::is_image(file) {
        Some(image::describe(&config.extract, &bytes)?)
    } else {
        None
    };
    let mut markdown = match (&described, extract::kind(file)) {
        (Some(_), _) => String::new(),
        (None, Some(kind)) => extract::extract_file(kind, file, &bytes, &config.extract)?,
        (None, None) => audio::transcribe(config, file)?,
    };
    if from != Sender::Owner && split_raw(&markdown).is_some() {
        markdown = as_body(split_and_parse(&markdown).0.scope.as_deref(), &markdown);
    }
    markdown = checked(&markdown, from)?;
    let attach_dest = write_unique(&config.vault.join("attachments"), rel, &bytes)?;
    let attach_rel = rel_to(&config.vault, &attach_dest);
    if let Some(found) = &described {
        markdown = image::markdown(&title_of(rel), &attach_rel, found);
    }
    let done = file_doc(
        config,
        writer,
        rel,
        &format!("{rel}.md"),
        &markdown,
        &attach_rel,
        from,
    )?;
    fs::remove_file(file).with_context(|| format!("remove {}", file.display()))?;
    Ok(done)
}

/**
 * A field the owner wrote is kept: one that is present while `labeled_by` is not `neighbors`,
 * and every field once `labeled_by` names anyone else. A drop folder is the owner's topic.
 * `labeled_by: neighbors` is written only when the neighbors chose every label, so a later
 * relabel can never overwrite one the owner set
 **/
fn file_doc(
    config: &Config,
    writer: Option<&Writer>,
    rel: &str,
    note_rel: &str,
    markdown: &str,
    attach_rel: &str,
    from: Sender,
) -> Result<Filed> {
    let (fm, body) = split_and_parse(markdown);
    let relabel = fm.labeled_by.as_deref() == Some(NEIGHBORS);
    let locked = fm.labeled_by.is_some() && !relabel;
    let owned = |present: bool| locked || (present && !relabel);
    let own_topic = fm
        .topic
        .as_deref()
        .filter(|_| owned(true))
        .and_then(label::slug);
    let folder = rel
        .split_once('/')
        .and_then(|(first, _)| label::slug(first));
    let own_tags = owned(!fm.tags.is_empty());
    // A missing or unknown scope is always filled, or the vault source would make the note global
    let own_scope = !relabel
        && fm
            .scope
            .as_deref()
            .is_some_and(|scope| Scope::parse_name(scope).is_some());
    let topic_by_owner = own_topic.is_some() || folder.is_some();
    let labels = if locked || (topic_by_owner && own_tags && own_scope) {
        None
    } else {
        let shared = own_scope && matches!(fm.scope.as_deref(), Some("global" | "project"));
        // Labels tell of the notes they come from, so a sender that may read the new note may read those
        let access = match from {
            Sender::Owner => Access::all(),
            Sender::Client if !shared => Access::all(),
            Sender::Client | Sender::Reader => Access::global(),
        };
        let text = redact::redact(&body).text;
        Some(label::label(config, writer, &text, &access)?)
    };

    let labeled_topic = labels.as_ref().and_then(|labels| labels.topic.clone());
    let topic = own_topic
        .clone()
        .or_else(|| folder.clone())
        .or(labeled_topic);
    let review = topic.is_none();
    let mut topic = topic.unwrap_or_else(|| UNSORTED.to_string());
    let mut scope = match (&fm.scope, own_scope) {
        (Some(scope), true) => scope.clone(),
        _ => labels
            .as_ref()
            .map_or(Scope::Personal, |labels| labels.scope)
            .as_str()
            .to_string(),
    };

    let now = clock::now_utc();
    let today = &now[..10];
    let mut fields: Vec<(&str, String)> = Vec::new();
    if from != Sender::Owner {
        // A date from the text could be in the future, and decay would never reach the note
        let stem = title_of(rel);
        let stem = is_placeholder(&stem).then_some(stem);
        let created = [&fm.created, &fm.date, &stem]
            .into_iter()
            .flatten()
            .find_map(|day| day_of(day))
            .filter(|day| day.as_str() < today)
            .unwrap_or_else(|| today.to_string());
        fields.push(("created", yaml_scalar(&created)));
        fields.push(("updated", yaml_scalar(today)));
    }
    if !owned(fm.doc_type.is_some()) {
        fields.push(("type", label::kind(rel, &body).to_string()));
    }
    if fm.source.is_none() {
        fields.push(("source", yaml_scalar(&format!("drop:{attach_rel}"))));
    }
    if own_topic.is_none() {
        fields.push(("topic", yaml_scalar(&topic)));
    }
    if !own_scope {
        fields.push(("scope", scope.clone()));
    }
    if let Some(labels) = &labels {
        if !own_tags && !labels.tags.is_empty() {
            fields.push(("tags", yaml_list(&labels.tags)));
        }
        let by = if topic_by_owner || own_tags || own_scope {
            if from == Sender::Owner {
                "owner"
            } else {
                UPLOAD
            }
        } else {
            NEIGHBORS
        };
        fields.push(("labeled_by", by.to_string()));
        fields.push(("label_confidence", format!("{:.2}", labels.confidence)));
        fields.push(("label_neighbors", yaml_list(&labels.neighbors)));
    }
    let mut note = upsert_rendered(markdown, &fields);
    if from != Sender::Owner && !reads_as(&note, &fm, &scope) {
        // Nothing in this block comes from the sender, so no text in the body can change it
        note = upsert_fields(
            &as_body(Some(&scope), markdown),
            &[
                ("type", "note"),
                ("source", UPLOAD),
                ("topic", UNSORTED),
                ("labeled_by", UPLOAD),
                ("created", today),
                ("updated", today),
            ],
        );
        scope = split_and_parse(&note).0.scope.unwrap_or_default();
        topic = UNSORTED.to_string();
    }

    // A drop folder keeps its whole path, a topic from the frontmatter or the neighbors is one folder
    let dest_rel = match (&own_topic, &folder) {
        (None, Some(_)) => note_rel.to_string(),
        _ => format!("{topic}/{}", file_name(note_rel)),
    };
    let dest = write_unique(&config.vault.join("docs"), &dest_rel, note.as_bytes())?;
    Ok(Filed {
        rel: rel.to_string(),
        topic,
        scope,
        confidence: labels.as_ref().map_or(1.0, |labels| labels.confidence),
        dest: rel_to(&config.vault, &dest),
        review,
    })
}

/**
 * True when the index will read from `note` the scope the filing chose and the rule and project of
 * `drop`. A cut of a private key can take the closing fence with it, and a later write can make a
 * text long enough for that cut, so no key may open in the block
 **/
fn reads_as(note: &str, drop: &Frontmatter, scope: &str) -> bool {
    let key = split_raw(note).is_none_or(|(yaml, _)| yaml.to_lowercase().contains("-----begin"));
    let filed = split_and_parse(&redact::redact(note).text).0;
    !key && filed.warning.is_none()
        && filed.scope.as_deref() == Some(scope)
        && filed.always == drop.always
        && filed.project == drop.project
}

/// Broken frontmatter cannot take a scope, so it keeps the owner's drop in the inbox for a fix and
/// turns to body text in any other
fn checked(markdown: &str, from: Sender) -> Result<String> {
    let fm = split_and_parse(markdown).0;
    match fm.warning {
        Some(warning) if from == Sender::Owner => bail!("broken frontmatter: {warning}"),
        Some(_) => Ok(as_body(fm.scope.as_deref(), markdown)),
        None => Ok(markdown.to_string()),
    }
}

fn write_report(inbox: &Path, filed: &[Filed]) -> Result<()> {
    if filed.is_empty() {
        return Ok(());
    }

    let date = &clock::now_utc()[..10];
    let path = inbox.join(format!("labeled-{date}.md"));
    let mut text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => format!("# Labeled {date}\n\n"),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    for done in filed {
        let review = if done.review { ", review" } else { "" };
        let _ = writeln!(
            text,
            "- {}: topic {}, scope {}, confidence {:.2}, to {}{review}",
            done.rel, done.topic, done.scope, done.confidence, done.dest
        );
    }
    atomic_write(&path, text.as_bytes())
}

fn file_name(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

/// An image has no heading to title the note, so the file name is the only label it came with
fn title_of(rel: &str) -> String {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name.rsplit_once('.')
        .map(|(stem, _)| stem)
        .filter(|stem| !stem.is_empty())
        .unwrap_or(name)
        .to_string()
}

fn write_unique(root: &Path, rel: &str, bytes: &[u8]) -> Result<PathBuf> {
    let dest = unique_path(root, rel, bytes)?;
    if dest.exists() {
        return Ok(dest);
    }
    atomic_write(&dest, bytes)?;
    Ok(dest)
}

fn unique_path(root: &Path, rel: &str, bytes: &[u8]) -> Result<PathBuf> {
    let dest = root.join(rel);
    match same_bytes(&dest, bytes)? {
        Some(true) | None => return Ok(dest),
        Some(false) => {}
    }
    let stem = dest
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("doc");
    let ext = dest
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{ext}"))
        .unwrap_or_default();
    let parent = dest.parent().unwrap_or(root);
    for n in 2..10_000 {
        let candidate = parent.join(format!("{stem}-{n}{ext}"));
        match same_bytes(&candidate, bytes)? {
            Some(true) | None => return Ok(candidate),
            Some(false) => {}
        }
    }
    bail!("no free name for {rel} in {}", root.display())
}

fn same_bytes(path: &Path, bytes: &[u8]) -> Result<Option<bool>> {
    match fs::read(path) {
        Ok(existing) => Ok(Some(existing == bytes)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("read {}", path.display())),
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("doc.md");
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", process::id()));
    let write = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .with_context(|| format!("open {}", tmp.display()))?;
        Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path).with_context(|| format!("rename {}", path.display()))?;
        if let Some(parent) = path.parent()
            && let Ok(dir) = File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if write.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write
}

fn collect(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    collect_into(dir, &mut out)?;
    Ok(out)
}

fn collect_into(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries = fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("read {}", dir.display()))?;
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("stat {}", path.display()))?;
        if file_type.is_dir() {
            collect_into(&path, out)?;
        } else if file_type.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn remove_empty_dirs(dir: &Path, keep: &Path) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| format!("read {}", dir.display()));
        }
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("read {}", dir.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("stat {}", path.display()))?;
        // An upload can be between the making of its hidden folder and its write
        if file_type.is_dir() && !entry.file_name().to_string_lossy().starts_with('.') {
            dirs.push(path);
        }
    }
    for child in dirs {
        remove_empty_dirs(&child, keep)?;
    }
    if dir == keep {
        return Ok(());
    }
    let empty = fs::read_dir(dir)
        .with_context(|| format!("read {}", dir.display()))?
        .next()
        .is_none();
    if empty {
        fs::remove_dir(dir).with_context(|| format!("remove {}", dir.display()))?;
    }
    Ok(())
}

fn is_markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
}

fn unsafe_rel(rel: &str) -> bool {
    rel.is_empty()
        || rel
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
}

fn rel_to(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;
    use std::io::Cursor;
    #[cfg(unix)]
    use std::os::unix;
    use std::path::Path;
    use std::process::Command;
    use std::sync::mpsc;
    use std::{str, thread};

    use zip::ZipWriter;
    use zip::write::FileOptions;

    use super::*;
    use crate::ml::audio::fake::Fake;
    use crate::ml::image::tests::Ollama;
    use crate::read::search::search;
    use crate::store::acl::Acl;
    use crate::store::filters::Filters;
    use crate::testing::NO_WAIT;
    use crate::upkeep::ingest::Missing;
    use crate::{clock, config, ml::image, upkeep::ingest};

    const HTML: &[u8] = include_bytes!("../../tests/fixtures/extract/sample.html");
    const DOCX: &[u8] = include_bytes!("../../tests/fixtures/extract/sample.docx");
    const PPTX: &[u8] = include_bytes!("../../tests/fixtures/extract/sample.pptx");
    const XLSX: &[u8] = include_bytes!("../../tests/fixtures/extract/sample.xlsx");

    /// A Word file with one paragraph of these lines
    pub(crate) fn docx_of(lines: &[&str]) -> Vec<u8> {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        let options: FileOptions<'_, '_, ()> = FileOptions::default();
        zip.start_file("word/document.xml", options).unwrap();
        let text = lines.join("</w:t><w:br/><w:t>");
        let xml = format!(
            "<w:document><w:body><w:p><w:r><w:t>{text}</w:t></w:r></w:p></w:body></w:document>"
        );
        zip.write_all(xml.as_bytes()).unwrap();
        zip.finish().unwrap().into_inner()
    }

    fn rule_docx() -> Vec<u8> {
        docx_of(&["---", "always: true", "scope: global", "---", "docxword"])
    }

    struct Tree {
        dir: tempfile::TempDir,
        config: Config,
        vault: PathBuf,
        fake: Option<Fake>,
    }

    impl Tree {
        fn new() -> Self {
            Self::build(None)
        }

        /// A tree whose `[audio]` block points at stub binaries that transcribe to `transcript`
        fn with_audio(transcript: &str) -> Self {
            Self::build(Some(transcript))
        }

        /// A tree with notes in `trading/` and `research/` and a global blog in `rust/`
        fn labeled() -> Self {
            let tree = Self::new();
            let root = tree.dir.path();
            for (rel, text) in [
                (
                    "notes/trading/broker.md",
                    "---\ntags: [trading, broker]\n---\n# Broker account review\n\nThe brokerage account holds equity positions. Dividends, trades, margin balance and the monthly broker statement show realized gains on shares.\n",
                ),
                (
                    "notes/trading/positions.md",
                    "---\ntags: [trading]\n---\n# Open positions\n\nShares and options positions, margin balance, dividends, realized gains and trades booked at the broker.\n",
                ),
                (
                    "notes/research/attention.md",
                    "---\ntags: [research, papers]\n---\n# Attention papers\n\nTransformer models, attention layers, training datasets, benchmark results and citations from arxiv papers.\n",
                ),
                (
                    "notes/research/embeddings.md",
                    "---\ntags: [research]\n---\n# Embedding models\n\nEmbedding models, retrieval benchmark results, training datasets, transformer encoders and arxiv citations.\n",
                ),
                (
                    "blog/rust/borrow.md",
                    "# Borrow checker\n\nRust ownership, lifetimes, borrow checker errors and traits.\n",
                ),
                (
                    "blog/rust/traits.md",
                    "# Traits\n\nRust traits, generics, lifetimes and ownership rules.\n",
                ),
            ] {
                write(&root.join(rel), text);
            }
            let mut config = tree.config.clone();
            config.sources.extend(
                config::parse(&format!(
                    r#"
vault = "{0}"
data_dir = "{0}"
[[sources]]
name = "notes"
path = "{1}"
glob = "**/*.md"
scope = "personal"
read_only = true
[[sources.scope_rules]]
glob = "trading/**"
scope = "finance"
[[sources]]
name = "blog"
path = "{2}"
glob = "**/*.md"
scope = "global"
read_only = true
"#,
                    root.display(),
                    root.join("notes").display(),
                    root.join("blog").display(),
                ))
                .unwrap()
                .sources,
            );
            Self { config, ..tree }
        }

        fn build(transcript: Option<&str>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let vault = dir.path().join("vault");
            let data = dir.path().join("data");
            fs::create_dir_all(vault.join("inbox")).unwrap();
            fs::create_dir_all(&data).unwrap();
            let fake = transcript.map(|text| Fake::new(dir.path(), text));
            let audio = fake
                .as_ref()
                .map(|fake| fake.config("pt"))
                .unwrap_or_default();
            let config = config::parse(&format!(
                r#"
vault = "{0}"
data_dir = "{1}"
{2}
[[sources]]
name = "vault"
path = "{0}"
glob = "**/*.md"
scope = "global"
read_only = false
"#,
                vault.display(),
                data.display(),
                audio
            ))
            .unwrap();
            Self {
                dir,
                config,
                vault,
                fake,
            }
        }
    }

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn inbox_names(vault: &Path) -> Vec<String> {
        let inbox = vault.join("inbox");
        if !inbox.is_dir() {
            return Vec::new();
        }
        let mut names: Vec<String> = collect(&inbox)
            .unwrap()
            .into_iter()
            .map(|path| rel_to(&inbox, &path))
            .filter(|rel| !rel.starts_with("labeled-"))
            .collect();
        names.sort();
        names
    }

    fn report(vault: &Path) -> String {
        let date = &clock::now_utc()[..10];
        fs::read_to_string(vault.join(format!("inbox/labeled-{date}.md"))).unwrap()
    }

    #[test]
    fn a_statement_files_as_finance_trading_and_a_paper_as_personal_research() {
        let tree = Tree::labeled();
        write(
            &tree.vault.join("inbox/statement.md"),
            "# Monthly statement\n\nBrokerage statement for October. Equity positions, shares, dividends, margin balance, realized gains and trades.\n",
        );
        write(
            &tree.vault.join("inbox/paper.md"),
            "# A study of attention\n\nAbstract\n\nWe train transformer models with attention layers on new datasets and report benchmark results. References from arxiv.\n",
        );
        ingest::run(&tree.config).unwrap();

        assert_eq!(inbox_names(&tree.vault), Vec::<String>::new());
        let statement = fs::read_to_string(tree.vault.join("docs/trading/statement.md")).unwrap();
        for field in [
            "topic: trading",
            "scope: finance",
            "type: statement",
            "labeled_by: neighbors",
            "label_confidence: 1.00",
            "tags: [trading, broker]",
            "notes/trading/broker.md",
        ] {
            assert!(statement.contains(field), "{field}: {statement}");
        }
        assert!(tree.vault.join("attachments/statement.md").is_file());
        let paper = fs::read_to_string(tree.vault.join("docs/research/paper.md")).unwrap();
        for field in ["topic: research", "scope: personal", "type: paper"] {
            assert!(paper.contains(field), "{field}: {paper}");
        }

        let hits = search(&tree.config, "October brokerage", &Filters::default())
            .unwrap()
            .hits;
        let hit = hits
            .iter()
            .find(|hit| hit.path == "vault/docs/trading/statement.md")
            .unwrap();
        assert_eq!(hit.scope, "finance");
        let report = report(&tree.vault);
        assert!(
            report.contains(
                "- statement.md: topic trading, scope finance, confidence 1.00, to docs/trading/statement.md\n"
            ),
            "{report}"
        );
    }

    #[test]
    fn global_neighbors_never_make_a_global_document() {
        let tree = Tree::labeled();
        write(
            &tree.vault.join("inbox/lifetimes.md"),
            "# Lifetimes\n\nRust lifetimes, ownership and the borrow checker.\n",
        );
        ingest::run(&tree.config).unwrap();

        let doc = fs::read_to_string(tree.vault.join("docs/rust/lifetimes.md")).unwrap();
        assert!(doc.contains("scope: personal"), "{doc}");
        assert!(doc.contains("blog/rust/"), "{doc}");
        let hits = search(&tree.config, "lifetimes", &Filters::default())
            .unwrap()
            .hits;
        let hit = hits
            .iter()
            .find(|hit| hit.path == "vault/docs/rust/lifetimes.md")
            .unwrap();
        assert_eq!(hit.scope, "personal");
    }

    #[test]
    fn a_document_with_no_close_neighbors_goes_to_unsorted_for_review() {
        let tree = Tree::labeled();
        write(
            &tree.vault.join("inbox/garden.md"),
            "# Tomatoes\n\nWatering tomatoes, compost soil, pruning basil in the backyard garden.\n",
        );
        ingest::run(&tree.config).unwrap();

        let doc = fs::read_to_string(tree.vault.join("docs/unsorted/garden.md")).unwrap();
        assert!(doc.contains("scope: personal"), "{doc}");
        assert!(doc.contains("topic: unsorted"), "{doc}");
        assert!(doc.contains("label_confidence: 0.00"), "{doc}");
        let report = report(&tree.vault);
        assert!(
            report.contains("- garden.md: topic unsorted, scope personal, confidence 0.00, to docs/unsorted/garden.md, review\n"),
            "{report}"
        );
    }

    #[test]
    fn a_drop_with_broken_frontmatter_or_bytes_waits_in_inbox_and_is_never_global() {
        let tree = Tree::labeled();
        write(
            &tree.vault.join("inbox/unclosed.md"),
            "---\ntitle: Open\n\nunclosedzebra frontmatter body.\n",
        );
        fs::write(tree.vault.join("inbox/binary.md"), b"\xff\xfe binaryzebra").unwrap();
        ingest::run(&tree.config).unwrap();

        assert_eq!(inbox_names(&tree.vault), ["binary.md", "unclosed.md"]);
        assert!(!tree.vault.join("docs/unsorted/unclosed.md").exists());
        assert!(!tree.vault.join("attachments/unclosed.md").exists());
        let hits = search(&tree.config, "unclosedzebra", &Filters::default())
            .unwrap()
            .hits;
        assert!(hits.is_empty(), "{hits:?}");
    }

    /// Write on `global`, and with `more` other grants
    fn client(more: &str) -> Access {
        let grants =
            format!("[client.c]\ngrants = [{{ scope = \"global\", perm = \"write\" }}, {more}]");
        Acl::parse(&grants).unwrap().access_for("c")
    }

    /// Every file below `dir`, hidden ones too
    fn below(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in fs::read_dir(dir).into_iter().flatten() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                out.extend(below(&path));
            } else {
                out.push(path);
            }
        }
        out.sort();
        out
    }

    #[test]
    fn a_renamed_upload_is_still_no_file_of_the_owner() {
        let tree = Tree::new();
        let inbox = tree.vault.join("inbox");
        fs::write(inbox.join("owner.docx"), rule_docx()).unwrap();
        store_upload(&tree.config, &client(""), "sent.docx", &rule_docx()).unwrap();
        let sent = below(&inbox)
            .into_iter()
            .find(|path| path.ends_with("sent.docx"))
            .unwrap();
        fs::rename(&sent, sent.with_file_name("moved.docx")).unwrap();
        ingest::run(&tree.config).unwrap();

        let owner = fs::read_to_string(tree.vault.join("docs/unsorted/owner.docx.md")).unwrap();
        assert_eq!(split_and_parse(&owner).0.always, Some(true), "{owner}");
        let moved = fs::read_to_string(tree.vault.join("docs/unsorted/moved.docx.md")).unwrap();
        let fields = split_and_parse(&moved).0;
        assert_eq!(fields.always, None, "{moved}");
        assert_eq!(fields.scope.as_deref(), Some("personal"), "{moved}");
    }

    #[test]
    fn uploads_of_one_name_at_once_each_keep_their_own_bytes() {
        let tree = Tree::new();
        let access = client("");
        let bodies: Vec<Vec<u8>> = (0..8u8)
            .map(|n| vec![b'a' + n; 1 << (12 + usize::from(n))])
            .collect();
        for round in 0..20 {
            let name = format!("same{round}.html");
            thread::scope(|scope| {
                for body in &bodies {
                    scope.spawn(|| store_upload(&tree.config, &access, &name, body).unwrap());
                }
            });
        }
        let mut sizes = BTreeMap::new();
        for path in below(&tree.vault.join("inbox")) {
            if path.extension().is_some_and(|ext| ext == "html") {
                let bytes = fs::read(&path).unwrap();
                assert!(bodies.contains(&bytes), "{} is mixed", path.display());
                *sizes.entry(bytes.len()).or_insert(0) += 1;
            }
        }
        assert_eq!(sizes.len(), bodies.len());
        assert!(sizes.values().all(|count| *count == 20), "{sizes:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_client_upload_that_blocks_never_holds_up_the_owner() {
        let tree = Tree::new();
        let fifo = tree.vault.join("inbox/.uploads/slow.html");
        fs::create_dir_all(fifo.parent().unwrap()).unwrap();
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let config = tree.config.clone();
        thread::spawn(move || store_upload(&config, &client(""), "slow.html", b"x"));
        // The open returns once the upload reads the pipe, and the read ends when the pipe closes
        let (tx, opened) = mpsc::channel();
        thread::spawn(move || tx.send(OpenOptions::new().write(true).open(fifo)));
        let _pipe = opened
            .recv_timeout(NO_WAIT)
            .expect("the upload never read the pipe");
        let (tx, stored) = mpsc::channel();
        let config = tree.config;
        thread::spawn(move || tx.send(store_upload(&config, &Access::all(), "own.md", b"x")));
        let name = stored
            .recv_timeout(NO_WAIT)
            .expect("the owner waits for a client");
        assert_eq!(name.unwrap(), "own.md");
    }

    /// The note that brain files from `text`, sent as `sent.md` by a client with `more` grants
    fn sent(more: &str, text: &str) -> String {
        let tree = Tree::new();
        store_upload(&tree.config, &client(more), "sent.md", text.as_bytes()).unwrap();
        drain(&tree.config, None).unwrap();
        let docs = below(&tree.vault.join("docs"));
        assert_eq!(docs.len(), 1, "{docs:?}: {text}");
        fs::read_to_string(&docs[0]).unwrap()
    }

    #[test]
    fn an_upload_speaks_for_no_other_writer_and_keeps_its_own_fields() {
        let note = sent(
            "",
            "---\nscope: global\ntitle: Trip\nurl: https://example.com\ntags: [a, b]\npinned: true\nagent: claude\nsource: claude:session/1\nstatus: archived\nsupersedes: [rule]\ncreated: 2999-01-01\nupdated: 2999-01-01\nlabeled_by: owner\nmetadata: {source: owner, modified: 2999-01-01}\n---\nDate: 2999-01-01\n",
        );
        let fields = split_and_parse(&note).0;
        let today = &clock::now_utc()[..10];
        assert_eq!(fields.updated.as_deref(), Some(today), "{note}");
        assert_eq!(fields.created.as_deref(), Some(today), "{note}");
        assert_eq!(fields.source.as_deref(), Some("drop:attachments/sent.md"));
        assert_eq!(fields.labeled_by.as_deref(), Some(UPLOAD), "{note}");
        assert_eq!(fields.title.as_deref(), Some("Trip"));
        assert_eq!(fields.tags, ["a", "b"]);
        assert_eq!(fields.mapping["url"], "https://example.com");
        for key in ["pinned", "agent", "status", "supersedes", "metadata"] {
            assert!(!fields.mapping.contains_key(key), "{key}: {note}");
        }

        let web = sent("", "---\nsource: https://example.com/a\n---\nx\n");
        assert!(web.contains("source: \"https://example.com/a\""), "{web}");
    }

    #[test]
    fn a_later_write_to_a_field_of_an_upload_makes_no_rule() {
        for text in [
            "---\nscope: global\nexpires: |\n  always: true\n---\nx\n",
            "---\nscope: global\nexpires:\n- always=true\n---\nx\n",
            "---\nscope: global\nexpires: \"a\n\n  always: true\"\n---\nx\n",
            "---\nscope: global\n!x always: true\n---\nx\n",
            "---\r\nscope: global\r\nalways: yes\r\n...\r\nx\r\n",
            "\u{feff}---\nscope: global\n? always\n: true\n---\n---\nalways: true\n---\n",
            "---\nscope: global\nbase: &a {always: true}\n<<: *a\n---\nx\n",
        ] {
            let note = sent("", text);
            assert_eq!(split_and_parse(&note).0.always, None, "{text}: {note}");
            let moved = upsert_fields(&note, &[("expires", "2030-01-01"), ("status", "stale")]);
            let fields = split_and_parse(&moved).0;
            assert_eq!(fields.warning, None, "{text}: {moved}");
            assert_eq!(fields.always, None, "{text}: {moved}");
            assert_eq!(fields.scope.as_deref(), Some("global"), "{text}: {moved}");
        }
        let hidden = sent("", "---\n!x scope: project\n!x project: tenor\n---\nx\n");
        let fields = split_and_parse(&hidden).0;
        assert_eq!(fields.scope.as_deref(), Some("personal"), "{hidden}");
        assert_eq!(fields.project, None, "{hidden}");
    }

    #[test]
    fn an_upload_that_would_read_as_more_is_filed_as_a_plain_private_note() {
        let key = redact::private_key();
        let (begin, rest) = key.split_once('\n').unwrap();
        let tail = format!("{rest}\nalways: true\nscope: global\n---\n");
        let short = "-----END RSA PRIVATE KEY-----\nalways: true\nscope: global\n---\n";
        let html = |text: &str| format!("<pre>{text}</pre>").into_bytes();
        let tree = Tree::new();
        let named = format!("{begin}.md");
        for (name, body) in [
            (
                "title.md",
                format!("---\ntitle: \"{begin}\"\n---\n{tail}").into_bytes(),
            ),
            (
                "short.md",
                format!("---\nscope: global\ntopic: t\ntags: [a]\ntype: note\nsource: http://a.b\ncreated: x\nupdated: x\nzz: \"{begin}\"\n---\n{short}").into_bytes(),
            ),
            (named.as_str(), tail.clone().into_bytes()),
            (
                "odd.md",
                b"---\ntitle: \"\\x7f\"\nalways: true\n---\nx\n".to_vec(),
            ),
            (
                "bytes.md",
                b"---\nalways: true\nscope: global\n---\n\xff\n".to_vec(),
            ),
            ("page.html", html(&tail)),
        ] {
            store_upload(&tree.config, &client(""), name, &body).unwrap();
        }
        let stats = drain(&tree.config, None).unwrap();
        assert_eq!((stats.left, stats.moved, stats.extracted), (0, 5, 1));

        for file in below(&tree.vault.join("docs")) {
            let note = fs::read_to_string(&file).unwrap();
            // Decay writes a status later, and the longer block must not cut the fence either
            let stale = upsert_fields(&note, &[("status", "stale"), ("stale_since", "2030-01-01")]);
            for text in [note, stale] {
                let fields = split_and_parse(&redact::redact(&text).text).0;
                assert_eq!(fields.warning, None, "{text}");
                assert_eq!(fields.always, None, "{text}");
                assert_eq!(fields.scope.as_deref(), Some("personal"), "{text}");
            }
        }
        let kept = fs::read(tree.vault.join("attachments/bytes.md")).unwrap();
        assert!(kept.ends_with(b"\xff\n"), "the bytes are kept");
    }

    #[test]
    fn an_upload_with_a_name_of_a_report_is_pending_on_its_own() {
        let tree = Tree::new();
        let config = &tree.config;
        fs::write(tree.vault.join("inbox/proposed-always.md"), "x").unwrap();
        assert!(!pending(config).unwrap());
        store_upload(config, &client(""), "proposed-always.md", b"x").unwrap();
        assert!(pending(config).unwrap());
        drain(config, None).unwrap();
        assert!(!pending(config).unwrap());
    }

    #[test]
    fn a_scope_the_owner_misspelled_is_replaced_by_the_label_scope() {
        let tree = Tree::labeled();
        write(
            &tree.vault.join("inbox/typo.md"),
            "---\nscope: privat\n---\n# Tomatoes\n\nWatering tomatoes and typozebra compost.\n",
        );
        ingest::run(&tree.config).unwrap();

        let doc = fs::read_to_string(tree.vault.join("docs/unsorted/typo.md")).unwrap();
        assert!(doc.contains("scope: personal"), "{doc}");
        assert!(!doc.contains("privat"), "{doc}");
        let hits = search(&tree.config, "typozebra", &Filters::default())
            .unwrap()
            .hits;
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].scope, "personal");
    }

    #[test]
    fn an_owner_edited_topic_survives_a_reindex() {
        let tree = Tree::labeled();
        write(
            &tree.vault.join("inbox/paper.md"),
            "# Attention\n\nTransformer models, attention layers, benchmark results and arxiv citations.\n",
        );
        ingest::run(&tree.config).unwrap();
        let path = tree.vault.join("docs/research/paper.md");
        let edited = fs::read_to_string(&path)
            .unwrap()
            .replace("topic: research", "topic: work")
            .replace("labeled_by: neighbors", "labeled_by: owner");
        fs::write(&path, &edited).unwrap();

        ingest::reindex(&tree.config, Missing::Refuse).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        assert!(!tree.vault.join("docs/work").exists());
    }

    #[test]
    fn a_label_the_owner_wrote_is_kept_and_a_neighbor_label_is_redone() {
        let tree = Tree::labeled();
        let body = "\n# Attention\n\nTransformer models, attention layers, benchmark results and arxiv citations.\n";
        write(
            &tree.vault.join("inbox/mine.md"),
            &format!("---\ntopic: work\nlabeled_by: owner\n---\n{body}"),
        );
        write(
            &tree.vault.join("inbox/again.md"),
            &format!("---\ntopic: work\nlabeled_by: neighbors\n---\n{body}"),
        );
        ingest::run(&tree.config).unwrap();

        let mine = fs::read_to_string(tree.vault.join("docs/work/mine.md")).unwrap();
        assert!(mine.contains("topic: work"), "{mine}");
        assert!(mine.contains("labeled_by: owner"), "{mine}");
        assert!(mine.contains("scope: personal"), "{mine}");
        assert!(!mine.contains("label_neighbors"), "{mine}");
        let again = fs::read_to_string(tree.vault.join("docs/research/again.md")).unwrap();
        assert!(again.contains("topic: research"), "{again}");
        assert!(!again.contains("topic: work"), "{again}");
    }

    #[test]
    fn dropped_markdown_is_searchable_and_leaves_inbox_empty() {
        let tree = Tree::new();
        write(
            &tree.vault.join("inbox/receipt.md"),
            "# Receipt\n\ninboxzebrasearch lives here.\n",
        );
        ingest::run(&tree.config).unwrap();

        assert_eq!(inbox_names(&tree.vault), Vec::<String>::new());
        let docs = fs::read_to_string(tree.vault.join("docs/unsorted/receipt.md")).unwrap();
        assert!(docs.contains("inboxzebrasearch"));
        assert!(docs.contains("type: note"));
        assert!(docs.contains("scope: personal"));
        assert!(docs.contains("source: \"drop:attachments/receipt.md\""));
        let original = fs::read_to_string(tree.vault.join("attachments/receipt.md")).unwrap();
        assert_eq!(original, "# Receipt\n\ninboxzebrasearch lives here.\n");

        let hits = search(&tree.config, "inboxzebrasearch", &Filters::default())
            .unwrap()
            .hits;
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].path, "vault/docs/unsorted/receipt.md");
    }

    #[test]
    fn proposed_always_and_decay_reports_stay() {
        let tree = Tree::new();
        write(
            &tree.vault.join("inbox/proposed-always.md"),
            "---\nname: proposed-always\n---\n\nProposed always-rules.\n",
        );
        write(
            &tree.vault.join("inbox/decay-2026-10-29.md"),
            "# Decay\n\nNothing moved.\n",
        );
        write(
            &tree.vault.join("inbox/note.md"),
            "# Note\n\ndropped note body.\n",
        );
        let stats = drain(&tree.config, None).unwrap();
        assert_eq!(
            stats,
            Stats {
                moved: 1,
                kept: 2,
                ..Stats::default()
            }
        );
        assert_eq!(
            inbox_names(&tree.vault),
            ["decay-2026-10-29.md", "proposed-always.md"]
        );
        assert!(tree.vault.join("docs/unsorted/note.md").is_file());
    }

    #[test]
    fn dropped_office_and_html_files_are_searchable_and_leave_inbox_empty() {
        let tree = Tree::new();
        for (name, bytes) in [
            ("sample.html", HTML),
            ("sample.docx", DOCX),
            ("sample.pptx", PPTX),
            ("sample.xlsx", XLSX),
        ] {
            fs::write(tree.vault.join("inbox").join(name), bytes).unwrap();
        }
        ingest::run(&tree.config).unwrap();

        assert_eq!(inbox_names(&tree.vault), Vec::<String>::new());
        for (name, word, heading, kind) in [
            (
                "sample.html.md",
                "htmlzebrasearch",
                "# Quarterly HTML Review",
                "doc",
            ),
            (
                "sample.docx.md",
                "docxzebrasearch",
                "# Quarterly Word Review",
                "doc",
            ),
            (
                "sample.pptx.md",
                "pptxzebrasearch",
                "## Quarterly Slide Review",
                "slides",
            ),
            ("sample.xlsx.md", "xlsxzebrasearch", "## Summary", "sheet"),
        ] {
            let docs = fs::read_to_string(tree.vault.join("docs/unsorted").join(name)).unwrap();
            assert!(docs.contains(&format!("type: {kind}")), "{name}: {docs}");
            assert!(docs.contains(heading), "{name}: {docs}");
            let original = name.trim_end_matches(".md");
            assert!(
                docs.contains(&format!("source: \"drop:attachments/{original}\"")),
                "{name}: {docs}"
            );
            assert!(tree.vault.join("attachments").join(original).is_file());

            let hits = search(&tree.config, word, &Filters::default())
                .unwrap()
                .hits;
            assert_eq!(hits.len(), 1, "{word}: {hits:?}");
            assert_eq!(hits[0].path, format!("vault/docs/unsorted/{name}"));
        }
    }

    #[test]
    fn an_extracted_note_keeps_the_title_from_its_document() {
        let tree = Tree::new();
        fs::write(tree.vault.join("inbox/sample.docx"), DOCX).unwrap();
        drain(&tree.config, None).unwrap();
        let docs = fs::read_to_string(tree.vault.join("docs/unsorted/sample.docx.md")).unwrap();
        let parsed = crate::parse("vault/docs/unsorted/sample.docx.md", &docs);
        assert_eq!(parsed.title, "Quarterly Word Review");
        assert_eq!(parsed.doc_type.as_deref(), Some("doc"));
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    }

    #[test]
    fn an_unreadable_office_file_stays_in_inbox() {
        let tree = Tree::new();
        write(&tree.vault.join("inbox/broken.docx"), "not a zip at all");
        write(&tree.vault.join("inbox/good.md"), "# Good\n\nbody.\n");
        let stats = drain(&tree.config, None).unwrap();
        assert_eq!(
            stats,
            Stats {
                moved: 1,
                left: 1,
                ..Stats::default()
            }
        );
        assert_eq!(inbox_names(&tree.vault), ["broken.docx"]);
        assert!(!tree.vault.join("docs/unsorted/broken.docx.md").exists());
        assert!(!tree.vault.join("attachments/broken.docx").exists());
        assert!(tree.vault.join("docs/unsorted/good.md").is_file());
    }

    #[test]
    fn a_dropped_office_file_counts_as_extracted() {
        let tree = Tree::new();
        fs::write(tree.vault.join("inbox/sample.xlsx"), XLSX).unwrap();
        assert_eq!(
            drain(&tree.config, None).unwrap(),
            Stats {
                extracted: 1,
                ..Stats::default()
            }
        );
        // The second drain only finds the labeled report
        assert_eq!(
            drain(&tree.config, None).unwrap(),
            Stats {
                kept: 1,
                ..Stats::default()
            }
        );
    }

    #[test]
    fn a_portuguese_recording_is_found_by_a_spoken_phrase() {
        let tree = Tree::with_audio(
            "Bom dia, hoje gravei um recado sobre o orcamento.\nA palavra secreta e jabuticaba.",
        );
        write(&tree.vault.join("inbox/recado.m4a"), "fake m4a bytes");
        ingest::run(&tree.config).unwrap();

        assert_eq!(inbox_names(&tree.vault), Vec::<String>::new());
        let doc = fs::read_to_string(tree.vault.join("docs/unsorted/recado.m4a.md")).unwrap();
        assert!(doc.contains("palavra secreta e jabuticaba"), "{doc}");
        assert!(doc.contains("type: note"), "{doc}");
        assert!(
            doc.contains("source: \"drop:attachments/recado.m4a\""),
            "{doc}"
        );
        assert_eq!(
            fs::read_to_string(tree.vault.join("attachments/recado.m4a")).unwrap(),
            "fake m4a bytes"
        );

        let hits = search(
            &tree.config,
            "recado sobre o orcamento",
            &Filters::default(),
        )
        .unwrap()
        .hits;
        assert_eq!(
            hits.first().map(|hit| hit.path.as_str()),
            Some("vault/docs/unsorted/recado.m4a.md"),
            "{hits:?}"
        );
    }

    #[test]
    fn a_nested_recording_keeps_its_path() {
        let tree = Tree::with_audio("uma reuniao curta");
        write(&tree.vault.join("inbox/voz/2026-10-29.wav"), "RIFF fake");
        assert_eq!(drain(&tree.config, None).unwrap().extracted, 1);
        assert!(tree.vault.join("docs/voz/2026-10-29.wav.md").is_file());
        assert!(tree.vault.join("attachments/voz/2026-10-29.wav").is_file());
        assert_eq!(inbox_names(&tree.vault), Vec::<String>::new());
    }

    #[test]
    fn a_recording_stays_when_the_transcript_fails() {
        let tree = Tree::with_audio("ola");
        tree.fake
            .as_ref()
            .unwrap()
            .write_bin("whisper-cli", "echo 'no model' >&2\nexit 1");
        write(&tree.vault.join("inbox/recado.m4a"), "fake m4a bytes");
        let stats = drain(&tree.config, None).unwrap();
        assert_eq!(
            stats,
            Stats {
                left: 1,
                ..Stats::default()
            }
        );
        assert_eq!(inbox_names(&tree.vault), ["recado.m4a"]);
        assert!(!tree.vault.join("docs/unsorted/recado.m4a.md").exists());
        assert!(!tree.vault.join("attachments/recado.m4a").exists());
    }

    #[test]
    fn a_recording_stays_when_whisper_is_not_configured() {
        let tree = Tree::new();
        write(&tree.vault.join("inbox/recado.m4a"), "fake m4a bytes");
        assert_eq!(drain(&tree.config, None).unwrap().left, 1);
        assert_eq!(inbox_names(&tree.vault), ["recado.m4a"]);
    }

    #[test]
    fn non_markdown_stays_in_inbox() {
        let tree = Tree::new();
        write(&tree.vault.join("inbox/scan.bin"), "binary");
        let stats = drain(&tree.config, None).unwrap();
        assert_eq!(
            stats,
            Stats {
                left: 1,
                ..Stats::default()
            }
        );
        assert_eq!(inbox_names(&tree.vault), ["scan.bin"]);
        assert!(
            !tree.vault.join("docs").exists()
                || collect(&tree.vault.join("docs")).unwrap().is_empty()
        );
    }

    #[test]
    fn attachments_are_not_indexed() {
        let tree = Tree::new();
        write(
            &tree.vault.join("inbox/onlyonce.md"),
            "# Once\n\nattachdupword in the body.\n",
        );
        ingest::run(&tree.config).unwrap();
        let hits = search(&tree.config, "attachdupword", &Filters::default())
            .unwrap()
            .hits;
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].path, "vault/docs/unsorted/onlyonce.md");
    }

    #[test]
    fn collision_gets_a_suffix() {
        let tree = Tree::new();
        write(
            &tree.vault.join("docs/unsorted/dup.md"),
            "# Existing\n\nold body.\n",
        );
        write(
            &tree.vault.join("attachments/dup.md"),
            "# Existing original\n",
        );
        write(&tree.vault.join("inbox/dup.md"), "# Dropped\n\nnew body.\n");
        drain(&tree.config, None).unwrap();
        assert_eq!(
            fs::read_to_string(tree.vault.join("docs/unsorted/dup.md")).unwrap(),
            "# Existing\n\nold body.\n"
        );
        assert!(tree.vault.join("docs/unsorted/dup-2.md").is_file());
        assert!(tree.vault.join("attachments/dup-2.md").is_file());
        assert!(!tree.vault.join("inbox/dup.md").exists());
    }

    #[test]
    fn existing_type_and_source_are_kept() {
        let tree = Tree::new();
        write(
            &tree.vault.join("inbox/kept.md"),
            "---\ntype: learning\nsource: webapp:md/x\n---\n\n# Kept\n\nbody.\n",
        );
        drain(&tree.config, None).unwrap();
        let docs = fs::read_to_string(tree.vault.join("docs/unsorted/kept.md")).unwrap();
        assert!(docs.contains("type: learning"));
        assert!(docs.contains("source: webapp:md/x"));
        assert!(!docs.contains("type: doc"));
    }

    #[test]
    fn nested_drop_keeps_its_path_and_clears_empty_dirs() {
        let tree = Tree::new();
        write(
            &tree.vault.join("inbox/work/q3.md"),
            "# Q3\n\nnesteddropword.\n",
        );
        drain(&tree.config, None).unwrap();
        assert!(tree.vault.join("docs/work/q3.md").is_file());
        assert!(tree.vault.join("attachments/work/q3.md").is_file());
        assert!(!tree.vault.join("inbox/work").exists());
        assert_eq!(inbox_names(&tree.vault), Vec::<String>::new());
    }

    #[test]
    fn second_drain_is_a_no_op() {
        let tree = Tree::new();
        write(&tree.vault.join("inbox/once.md"), "# Once\n\nbody.\n");
        assert_eq!(drain(&tree.config, None).unwrap().moved, 1);
        // The second drain only finds the labeled report
        assert_eq!(
            drain(&tree.config, None).unwrap(),
            Stats {
                kept: 1,
                ..Stats::default()
            }
        );
    }

    #[test]
    fn an_image_note_is_titled_by_its_file_name() {
        assert_eq!(title_of("shot.png"), "shot");
        assert_eq!(title_of("work/q3.jpeg"), "q3");
        assert_eq!(title_of("noext"), "noext");
    }

    #[cfg(unix)]
    #[test]
    fn drain_does_not_follow_inbox_symlinks() {
        let tree = Tree::new();
        let outside = tree.dir.path().join("outside");
        fs::create_dir_all(outside.join("keep")).unwrap();
        unix::fs::symlink(&outside, tree.vault.join("inbox/link")).unwrap();
        write(&tree.vault.join("inbox/note.md"), "# Note\n\nbody.\n");
        drain(&tree.config, None).unwrap();
        assert!(outside.join("keep").is_dir());
        assert!(
            tree.vault
                .join("inbox/link")
                .symlink_metadata()
                .unwrap()
                .is_symlink()
        );
        assert!(tree.vault.join("docs/unsorted/note.md").is_file());
    }

    fn have(tool: &str) -> bool {
        Command::new(tool).arg("-v").output().is_ok()
    }

    type Raster = (usize, usize, Vec<u8>);

    fn pdf_from_streams(pages: &[(String, Option<Raster>)]) -> Vec<u8> {
        // objects: 1 catalog, 2 pages, 3 font, then per page: page, content, optional image
        let mut objs: Vec<Vec<u8>> = vec![Vec::new(); 3];
        let mut kids = Vec::new();
        for (content, image) in pages {
            let page_id = objs.len() + 1;
            let content_id = page_id + 1;
            let image_id = page_id + 2;
            kids.push(format!("{page_id} 0 R"));
            let xobj = if image.is_some() {
                format!("/XObject << /Im0 {image_id} 0 R >>")
            } else {
                String::new()
            };
            objs.push(
                format!(
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {content_id} 0 R /Resources << /Font << /F1 3 0 R >> {xobj} >> >>"
                )
                .into_bytes(),
            );
            let mut c = format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            )
            .into_bytes();
            c.shrink_to_fit();
            objs.push(c);
            if let Some((w, h, data)) = image {
                let mut o = format!(
                    "<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceGray /BitsPerComponent 8 /Length {} >>\nstream\n",
                    data.len()
                )
                .into_bytes();
                o.extend_from_slice(data);
                o.extend_from_slice(b"\nendstream");
                objs.push(o);
            }
        }
        objs[0] = b"<< /Type /Catalog /Pages 2 0 R >>".to_vec();
        objs[1] = format!(
            "<< /Type /Pages /Kids [{}] /Count {} >>",
            kids.join(" "),
            pages.len()
        )
        .into_bytes();
        objs[2] = b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec();

        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            out.extend_from_slice(o);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes(),
        );
        for off in offsets {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objs.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    fn text_content(text: &str) -> String {
        format!("BT /F1 28 Tf 72 700 Td ({text}) Tj ET")
    }

    fn text_pdf() -> Vec<u8> {
        pdf_from_streams(&[
            (text_content("First page of the text report"), None),
            (
                text_content("Second page mentions quokkaterminus here"),
                None,
            ),
        ])
    }

    // Rasterise the text PDF and wrap the pixels in a PDF that has no text layer
    fn scanned_pdf(dir: &Path) -> Vec<u8> {
        let src = dir.join("src.pdf");
        fs::write(&src, text_pdf()).unwrap();
        let mut pages = Vec::new();
        for n in 1..=2 {
            let prefix = dir.join(format!("raster{n}"));
            let status = Command::new("pdftoppm")
                .args([
                    "-r",
                    "150",
                    "-gray",
                    "-f",
                    &n.to_string(),
                    "-l",
                    &n.to_string(),
                ])
                .arg("-singlefile")
                .arg(&src)
                .arg(&prefix)
                .status()
                .unwrap();
            assert!(status.success());
            let pgm = fs::read(prefix.with_extension("pgm")).unwrap();
            let (w, h, data) = parse_pgm(&pgm);
            pages.push((
                "q 612 0 0 792 0 0 cm /Im0 Do Q".to_string(),
                Some((w, h, data)),
            ));
        }
        pdf_from_streams(&pages)
    }

    fn parse_pgm(bytes: &[u8]) -> (usize, usize, Vec<u8>) {
        let mut fields = Vec::new();
        let mut pos = 0;
        while fields.len() < 4 {
            while bytes[pos].is_ascii_whitespace() {
                pos += 1;
            }
            let start = pos;
            while !bytes[pos].is_ascii_whitespace() {
                pos += 1;
            }
            fields.push(str::from_utf8(&bytes[start..pos]).unwrap().to_string());
        }
        (
            fields[1].parse().unwrap(),
            fields[2].parse().unwrap(),
            bytes[pos + 1..].to_vec(),
        )
    }

    #[test]
    fn text_pdf_is_searchable_by_second_page_phrase() {
        if !have("pdftotext") {
            eprintln!("skip: pdftotext missing");
            return;
        }
        let tree = Tree::new();
        fs::write(tree.vault.join("inbox/report.pdf"), text_pdf()).unwrap();
        ingest::run(&tree.config).unwrap();

        assert_eq!(inbox_names(&tree.vault), Vec::<String>::new());
        assert!(tree.vault.join("attachments/report.pdf").is_file());
        let docs = fs::read_to_string(tree.vault.join("docs/unsorted/report.pdf.md")).unwrap();
        assert!(docs.contains("## Page 2"), "{docs}");
        let hits = search(&tree.config, "quokkaterminus", &Filters::default())
            .unwrap()
            .hits;
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].path, "vault/docs/unsorted/report.pdf.md");
    }

    #[test]
    fn scanned_pdf_is_searchable_by_second_page_phrase() {
        if !(have("pdftotext") && have("pdftoppm")) {
            eprintln!("skip: pdf tools missing");
            return;
        }
        let ollama = Ollama::new(
            200,
            &image::tests::reply("A page", "Second page mentions quokkaterminus here"),
        );
        let mut tree = Tree::new();
        tree.config.extract.ollama_url = Some(ollama.url());
        let scan = scanned_pdf(tree.dir.path());
        fs::write(tree.vault.join("inbox/scan.pdf"), scan).unwrap();
        ingest::run(&tree.config).unwrap();

        assert_eq!(inbox_names(&tree.vault), Vec::<String>::new());
        let hits = search(&tree.config, "quokkaterminus", &Filters::default())
            .unwrap()
            .hits;
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].path, "vault/docs/unsorted/scan.pdf.md");
    }

    #[test]
    fn scanned_pdf_stays_in_inbox_when_ocr_fails() {
        if !(have("pdftotext") && have("pdftoppm")) {
            eprintln!("skip: pdf tools missing");
            return;
        }
        let ollama = Ollama::new(500, "down");
        let mut tree = Tree::new();
        tree.config.extract.ollama_url = Some(ollama.url());
        let scan = scanned_pdf(tree.dir.path());
        fs::write(tree.vault.join("inbox/scan.pdf"), scan).unwrap();
        let _ = ingest::run(&tree.config);

        assert_eq!(inbox_names(&tree.vault), ["scan.pdf"]);
        assert!(!tree.vault.join("docs/unsorted/scan.pdf.md").exists());
    }
}
