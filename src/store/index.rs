use std::collections::{HashMap, HashSet};
use std::fmt::{Display, Formatter};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use std::{fmt, fs};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};

use crate::config::{self, Config, Scope, Source};
use crate::store::catalog::{
    broken_dst, catalog_for, lookup_target, percent_decode, resolve_links, resolved_dst, stem,
};
use crate::store::db::{self, ApplyCx, Doc};
use crate::store::sqlite::Db;
use crate::store::tasks::Tasks;
use crate::text::frontmatter::{UNREAD_FINANCE, split_and_parse};
use crate::text::marks::{Unmarked, marked_updated, strip_marks};
use crate::text::meta::{self, Meta};
use crate::text::props::Props;
use crate::text::title;
use crate::{ParsedDoc, clock, parse, parse_session, text::redact};

pub(crate) struct Indexed {
    pub(crate) db: Db,
    pub(crate) id: i64,
    /// Whether the doc has a row in `links`
    pub(crate) linked: bool,
    pub(crate) hash: String,
    pub(crate) rev: i64,
    pub(crate) scope: String,
    pub(crate) always: bool,
}

pub(crate) struct Prepared {
    pub(crate) db: Db,
    pub(crate) doc: Doc,
    pub(crate) chunks: Vec<db::Chunk>,
    pub(crate) meta: Meta,
    pub(crate) links: Vec<crate::Link>,
    pub(crate) tasks: Tasks,
    pub(crate) redacted: Vec<String>,
}

/**
 * Indexes the files one write changed, on the writer thread inside the caller's open transactions,
 * and returns the docs to embed. It reads no other file. A file that is gone, hidden or outside
 * the source glob loses its row, and links to it turn broken as in a full ingest
 **/
pub fn index_paths(
    index: &Connection,
    personal: &Connection,
    config: &Config,
    source: &Source,
    files: &[PathBuf],
) -> Result<Vec<(Db, i64)>> {
    let conn = |db| match db {
        Db::Index => index,
        Db::Personal => personal,
    };
    let mut fresh = Vec::new();
    for file in files {
        let rel = source.rel(file);
        let path = format!("{}/{rel}", source.name);
        let existing = existing_rows(index, personal, &path)?;
        let text = if indexed_file(source, &config.vault, file, &rel) {
            read_text(source, file)?
        } else {
            None
        };
        let Some((hash, text)) = text else {
            for row in existing.get(&path).into_iter().flatten() {
                drop_doc(index, personal, conn(row.db), row.db, &path)?;
            }
            continue;
        };
        let prep = prepare(source, file, path.clone(), hash, &text, &existing);
        let rows = existing.get(&path).map(Vec::as_slice).unwrap_or_default();
        // Two rows are what a crash between the commits of the two databases leaves
        if rows.len() == 1
            && rows.iter().all(|row| {
                row.db == prep.db
                    && row.hash == prep.doc.hash
                    && row.scope == prep.doc.scope
                    && row.always == prep.doc.always
            })
        {
            continue;
        }

        for row in rows.iter().filter(|row| row.db != prep.db) {
            drop_doc(index, personal, conn(row.db), row.db, &path)?;
        }
        let event = (!prep.redacted.is_empty()).then(|| {
            (
                "redact".to_string(),
                redact::event_payload(&prep.doc.path, &prep.redacted),
            )
        });
        let tx = conn(prep.db);
        let id = db::write_doc(
            tx,
            &prep.doc,
            &prep.chunks,
            &[],
            &prep.tasks,
            event.as_ref(),
        )?;
        meta::store(tx, id, &prep.meta)?;
        fresh.push((prep.db, id, path, prep.links, prep.doc.props.aliases));
    }

    // Links go in after every changed row, so links between the changed files resolve
    let mut targets = HashSet::new();
    for (_, _, _, links, _) in &fresh {
        for link in links {
            for target in [link.target.clone(), percent_decode(&link.target)] {
                let target = lookup_target(&target);
                if !target.is_empty() {
                    targets.insert(target.to_string());
                }
            }
        }
    }
    let catalog = catalog_for(index, personal, config, &targets)?;
    for (db, id, path, links, _) in &fresh {
        db::write_links(conn(*db), *id, &resolve_links(path, links, &catalog))?;
    }
    repair_broken_for(index, personal, config, &fresh)?;
    Ok(fresh.into_iter().map(|(db, id, ..)| (db, id)).collect())
}

/// `index_paths` in transactions of its own, which it commits. The caller holds none
pub(crate) fn index_now(
    cx: &ApplyCx<'_>,
    source: &Source,
    files: &[PathBuf],
) -> Result<Vec<(Db, i64)>> {
    let config = cx.config.context("writer has no config")?;
    let index = cx.index.unchecked_transaction()?;
    let personal = cx.personal.unchecked_transaction()?;
    let embeds = index_paths(&index, &personal, config, source, files)?;
    personal.commit()?;
    index.commit()?;
    Ok(embeds)
}

/// Bytes of a session archive's end that its doc hash covers
const TAIL_BYTES: u64 = 4096;

/// Bytes of a session archive's head that hold its frontmatter, for `index_tail` to read `updated`
const HEAD_BYTES: u64 = 16 * 1024;

/// The later of two times, compared on their `YYYY-MM-DDTHH:MM:SS` part
fn later(left: Option<String>, right: Option<String>) -> Option<String> {
    match (left, right) {
        (Some(left), Some(right)) => {
            let key = |ts: &str| ts.get(..19).unwrap_or(ts).to_string();
            Some(if key(&right) > key(&left) {
                right
            } else {
                left
            })
        }
        (left, right) => left.or(right),
    }
}

/**
 * A session archive in `raw/` is written whole or grown by an append, never edited in place, so its
 * doc hash is its length and the sha of its last bytes. A file that still holds those bytes at that
 * length grew by an append, and only the part past it needs a parse. `n` is how many bytes the sha
 * covers, which a collector picks from the text it last sent
 **/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tail {
    pub len: u64,
    pub n: u64,
    pub sha: String,
}

/// How a session file stands against the tail its doc row records
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grew {
    Same,
    /// The file holds the recorded bytes and more, from this offset
    Longer(u64),
}

impl Tail {
    /// The tail of a whole file
    pub fn of(bytes: &[u8]) -> Self {
        Self::after(0, bytes)
    }

    /// The tail of a file `before` bytes long that `segment` was appended to
    pub fn after(before: u64, segment: &[u8]) -> Self {
        let len = len64(segment.len());
        let n = len.min(TAIL_BYTES);
        let start = usize::try_from(len - n).unwrap_or(0);
        Self {
            len: before + len,
            n,
            sha: sha256_hex(&segment[start..]),
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.strip_prefix("tail:")?.splitn(3, ':');
        let len = parts.next()?.parse().ok()?;
        let n: u64 = parts.next()?.parse().ok()?;
        let sha = parts.next()?.to_string();
        (n <= len && n <= TAIL_BYTES && sha.len() == 64).then_some(Self { len, n, sha })
    }

    /// `None` when the file is shorter or its bytes at the recorded end differ
    pub fn check(&self, file: &mut fs::File) -> Result<Option<Grew>> {
        let len = file.metadata()?.len();
        if len < self.len {
            return Ok(None);
        }

        let mut tail = vec![0; usize::try_from(self.n)?];
        file.seek(SeekFrom::Start(self.len - self.n))?;
        file.read_exact(&mut tail)?;
        if sha256_hex(&tail) != self.sha {
            return Ok(None);
        }
        Ok(Some(if len == self.len {
            Grew::Same
        } else {
            Grew::Longer(self.len)
        }))
    }
}

impl Display for Tail {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "tail:{}:{}:{}", self.len, self.n, self.sha)
    }
}

pub(crate) fn len64(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

pub(crate) fn doc_hash(source: &Source, bytes: &[u8]) -> String {
    if source.name == config::SESSIONS {
        Tail::of(bytes).to_string()
    } else {
        sha256_hex(bytes)
    }
}

/**
 * Indexes what a session file holds past `from`, on the writer thread inside the caller's
 * transactions: new chunks, their FTS rows, their links and the doc's tail. Rows the doc already
 * has stay, so only the new chunks wait for a vector. A row that does not describe the first
 * `from` bytes gets a full parse instead
 **/
pub fn index_tail(
    index: &Connection,
    personal: &Connection,
    config: &Config,
    source: &Source,
    file: &Path,
    from: u64,
) -> Result<Vec<(Db, i64)>> {
    let path = format!("{}/{}", source.name, source.rel(file));
    let mut handle = fs::File::open(file).with_context(|| format!("open {}", file.display()))?;
    let mut row = None;
    for (db, conn) in [(Db::Index, index), (Db::Personal, personal)] {
        let found = conn
            .query_row(
                "SELECT id, hash, title FROM docs WHERE path = ?1",
                [&path],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some(found) = found {
            row = Some((db, found));
            break;
        }
    }
    let known = row.as_ref().and_then(|(_, (_, hash, _))| Tail::parse(hash));
    let fits = match &known {
        Some(tail) if tail.len == from => tail.check(&mut handle)?.is_some(),
        _ => false,
    };
    let (Some((db, (id, _, title))), true) = (row, fits) else {
        return index_paths(index, personal, config, source, &[file.to_path_buf()]);
    };

    // The frontmatter's `updated`, which a full parse weighs against the last mark the same way
    let mut head = Vec::new();
    handle.seek(SeekFrom::Start(0))?;
    (&mut handle).take(HEAD_BYTES).read_to_end(&mut head)?;
    let head = parse(file, &redact::redact(&String::from_utf8_lossy(&head)).text);
    let head_updated = head.updated.or(head.date);

    let mut bytes = Vec::new();
    handle.seek(SeekFrom::Start(from))?;
    handle.read_to_end(&mut bytes)?;
    let len = from + len64(bytes.len());
    let end = if len64(bytes.len()) >= TAIL_BYTES {
        Tail::after(from, &bytes)
    } else {
        let start = len.saturating_sub(TAIL_BYTES);
        let mut last = Vec::new();
        handle.seek(SeekFrom::Start(start))?;
        handle.read_to_end(&mut last)?;
        Tail::after(start, &last)
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return index_paths(index, personal, config, source, &[file.to_path_buf()]);
    };

    let tx = match db {
        Db::Index => index,
        Db::Personal => personal,
    };
    let scanned = redact::redact(&text);
    let unmarked = strip_marks(&scanned.text);
    let parsed = parse_session(file, &unmarked.text);
    let first: i64 = tx.query_row(
        "SELECT IFNULL(MAX(ordinal) + 1, 0) FROM chunks WHERE doc_id = ?1",
        [id],
        |row| row.get(0),
    )?;
    let title: String = title;
    for (at, chunk) in parsed.chunks.iter().enumerate() {
        // The tail has no title heading of its own, while every chunk of a full parse sits under it
        let mut heading = chunk.heading_path.clone();
        if !title.is_empty() {
            heading.insert(0, title.clone());
        }
        tx.execute(
            "INSERT INTO chunks (doc_id, ordinal, heading, text, byte_start)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                id,
                first + i64::try_from(at)?,
                heading.join(" / "),
                chunk.text,
                i64::try_from(
                    from + len64(unmarked.file_offset(parsed.body_offset + chunk.start))
                )?,
            ],
        )?;
    }

    let mut targets = HashSet::new();
    for link in &parsed.links {
        for target in [link.target.clone(), percent_decode(&link.target)] {
            let target = lookup_target(&target);
            if !target.is_empty() {
                targets.insert(target.to_string());
            }
        }
    }
    let catalog = catalog_for(index, personal, config, &targets)?;
    for link in resolve_links(&path, &parsed.links, &catalog) {
        tx.execute(
            db::INSERT_LINK,
            rusqlite::params![id, link.dst, link.stored_kind()],
        )?;
    }
    tx.execute(
        "UPDATE docs SET hash = ?1, rev = rev + 1, updated = COALESCE(?3, updated) WHERE id = ?2",
        rusqlite::params![
            end.to_string(),
            id,
            later(head_updated, marked_updated(&scanned.text))
        ],
    )?;
    if !scanned.rules.is_empty() {
        db::insert_event(tx, "redact", &redact::event_payload(&path, &scanned.rules))?;
    }
    Ok(vec![(db, id)])
}

type Fresh = (Db, i64, String, Vec<crate::Link>, Vec<String>);

/// Points the broken links a changed note can now answer at it, without reading other broken links
fn repair_broken_for(
    index: &Connection,
    personal: &Connection,
    config: &Config,
    fresh: &[Fresh],
) -> Result<()> {
    if fresh.is_empty() {
        return Ok(());
    }

    let names: HashSet<String> = fresh.iter().map(|row| stem(&row.2)).collect();
    let aliases: HashSet<String> = fresh
        .iter()
        .flat_map(|row| row.4.iter().map(|alias| alias.to_lowercase()))
        .collect();
    let mut broken = HashSet::new();
    for conn in [index, personal] {
        let mut stmt = conn.prepare("SELECT DISTINCT dst FROM links WHERE dst LIKE 'broken:%'")?;
        for dst in stmt.query_map([], |row| row.get::<_, String>(0))? {
            let dst = dst?;
            let Some(target) = dst.strip_prefix("broken:") else {
                continue;
            };
            let target = lookup_target(target);
            let last = target.rsplit('/').next().unwrap_or(target);
            if names.contains(last) || aliases.contains(&target.to_lowercase()) {
                broken.insert(target.to_string());
            }
        }
    }
    let catalog = catalog_for(index, personal, config, &broken)?;
    for target in broken {
        if let Some((db, id)) = catalog.resolve(&target) {
            let (from, to) = (broken_dst(&target), resolved_dst(db, id));
            db::move_dst(index, &from, &to)?;
            db::move_dst(personal, &from, &to)?;
        }
    }
    Ok(())
}

// The same rule as the walk: no hidden part, not a held inbox drop, and inside the glob
pub(crate) fn indexed_file(source: &Source, vault: &Path, file: &Path, rel: &str) -> bool {
    file.starts_with(&source.path)
        && !rel.split('/').any(|part| part.starts_with('.'))
        && !skip_vault_path(vault, file)
        && source.matches_rel(rel)
}

pub(crate) fn read_text(source: &Source, file: &Path) -> Result<Option<(String, String)>> {
    let bytes = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("read {}", file.display())),
    };
    let hash = doc_hash(source, &bytes);
    if let Ok(text) = String::from_utf8(bytes) {
        Ok(Some((hash, text)))
    } else {
        eprintln!("skip {}: not utf-8", file.display());
        Ok(None)
    }
}

fn existing_rows(
    index: &Connection,
    personal: &Connection,
    path: &str,
) -> Result<HashMap<String, Vec<Indexed>>> {
    let mut rows = Vec::new();
    for (db, conn) in [(Db::Index, index), (Db::Personal, personal)] {
        let row = conn
            .query_row(
                "SELECT hash, rev, scope, id, EXISTS (SELECT 1 FROM links WHERE src = docs.id), always
                 FROM docs WHERE path = ?1",
                [path],
                |row| {
                    Ok(Indexed {
                        db,
                        hash: row.get(0)?,
                        rev: row.get(1)?,
                        scope: row.get(2)?,
                        id: row.get(3)?,
                        linked: row.get(4)?,
                        always: row.get(5)?,
                    })
                },
            )
            .optional()?;
        rows.extend(row);
    }
    Ok(HashMap::from([(path.to_string(), rows)]))
}

fn drop_doc(
    index: &Connection,
    personal: &Connection,
    conn: &Connection,
    db: Db,
    path: &str,
) -> Result<()> {
    if let Some(id) = db::remove_doc(conn, path)? {
        let (from, to) = (resolved_dst(db, id), broken_dst(path));
        db::move_dst(index, &from, &to)?;
        db::move_dst(personal, &from, &to)?;
    }
    Ok(())
}

/**
 * A scope the server forces for the file wins. Then the file's own frontmatter, then the source's
 * rules. A name brain does not take as it is can only narrow the scope of the folder. One that is no
 * scope, or that cannot be read, is private. In a repository it can be a word or a list of its own,
 * so there it leaves the scope of the folder
 **/
pub(crate) fn row_scope(source: &Source, file: &Path, named: Option<&str>) -> Scope {
    if let Some(forced) = source.forced_scope(file) {
        return forced;
    }

    let folder = source.scope_for(file);
    let named = named.unwrap_or_default();
    if named.trim().is_empty() {
        return folder;
    }

    if let Some(exact) = Scope::parse_name(named) {
        return exact;
    }

    folder.narrower(match Scope::parse_loose(named) {
        Some(known) => known,
        None if source.is_repo() => folder,
        None if named == UNREAD_FINANCE => Scope::Finance,
        None => Scope::Personal,
    })
}

/// What the owner has to mend in the frontmatter of a note, when it names a scope brain does not
/// take as it is, or hides an always-rule. The text quotes nothing of the note
pub(crate) fn wrong_scope(source: &Source, file: &Path, text: &str) -> Option<String> {
    let fields = split_and_parse(text).0;
    let named = fields.scope.as_deref().unwrap_or_default();
    let broken = fields.warning.is_some();
    let wrong = Scope::parse_name(named).is_none() && !named.trim().is_empty();
    if !wrong {
        return (broken && fields.always == Some(true))
            .then(|| "the frontmatter is broken, and the note is still an always-rule".into());
    }

    let folder = source.scope_for(file).as_str();
    let scope = row_scope(source, file, Some(named)).as_str();
    let what = if broken {
        "the frontmatter is broken"
    } else {
        "the scope is not spelled as brain takes it"
    };
    Some(if scope == folder {
        format!("{what}, so the note has the scope of its folder, {folder}")
    } else {
        format!("{what}, so the note is {scope} and not {folder} as its folder")
    })
}

/// A session is a transcript, so its frontmatter never makes it an always-rule
pub(crate) fn row_always(source: &Source, named: Option<bool>) -> bool {
    source.name != config::SESSIONS && named.unwrap_or(false)
}

pub(crate) fn prepare(
    source: &Source,
    file: &Path,
    path_key: String,
    hash: String,
    text: &str,
    existing: &HashMap<String, Vec<Indexed>>,
) -> Prepared {
    #[cfg(test)]
    tests::count_prepare(&source.path);
    let scanned = redact::redact(text);
    let sessions = source.name == config::SESSIONS;
    let unmarked = if sessions {
        strip_marks(&scanned.text)
    } else {
        Unmarked::whole(&scanned.text)
    };
    let parsed = if sessions {
        parse_session(file, &unmarked.text)
    } else {
        parse(file, &unmarked.text)
    };
    let scope = row_scope(source, file, parsed.scope.as_deref());
    let db = db_for(scope);
    let project = project_for(source, &source.rel(file), parsed.project.clone());
    let rev = existing
        .get(&path_key)
        .and_then(|rows| rows.iter().find(|row| row.db == db))
        .map_or(1, |row| row.rev + 1);
    let status = match parsed.status.as_deref() {
        Some(status @ ("active" | "stale" | "archived" | "superseded")) => status.to_string(),
        _ => "active".into(),
    };
    let created = parsed.created.clone().or_else(|| parsed.date.clone());
    let marked = if sessions {
        marked_updated(&scanned.text)
    } else {
        None
    };
    let mut chunks = db_chunks(&parsed);
    for chunk in &mut chunks {
        chunk.start = chunk.start.map(|start| {
            let at = usize::try_from(start).unwrap_or(usize::MAX);
            i64::try_from(unmarked.file_offset(at)).unwrap_or(start)
        });
    }
    let updated = later(
        parsed.updated.clone().or_else(|| parsed.date.clone()),
        marked,
    );
    Prepared {
        db,
        doc: Doc {
            path: path_key,
            hash,
            rev,
            title: title_of(file, &parsed),
            doc_type: parsed.doc_type.clone().unwrap_or_else(|| "doc".into()),
            scope: scope.as_str().to_string(),
            project,
            status,
            created,
            updated,
            agent: parsed.agent.clone(),
            source: parsed.source.clone(),
            name: parsed.name.clone().or_else(|| file_stem(file)),
            always: row_always(source, parsed.always),
            props: Props::of(&parsed),
        },
        chunks,
        tasks: if source.name == config::SESSIONS {
            Tasks::default()
        } else {
            Tasks::scan(text, &parsed.tags)
        },
        meta: meta::meta_of(&parsed),
        // A link in a stream a program pushed is text that was on screen. As a real link it would
        // list the stream as a backlink of every note it shows
        links: if source.forced_scope(file).is_some() {
            Vec::new()
        } else {
            parsed.links
        },
        redacted: scanned.rules,
    }
}

/**
 * The scope and the project a session file gets from an ingest, read from the whole text the way
 * `prepare` reads it. A redaction or a stripped mark can move the frontmatter fence, so a shorter
 * read could name another project than the index does
 **/
pub(crate) fn session_place(source: &Source, file: &Path, text: &str) -> (Scope, Option<String>) {
    let scanned = redact::redact(text);
    let fields = split_and_parse(&strip_marks(&scanned.text).text).0;
    (
        row_scope(source, file, fields.scope.as_deref()),
        project_for(source, &source.rel(file), fields.project),
    )
}

pub(crate) fn project_for(source: &Source, rel: &str, named: Option<String>) -> Option<String> {
    named.or_else(|| path_project(source, rel))
}

/// The project a file belongs to by where it sits, before its frontmatter has a say
pub fn path_project(source: &Source, rel: &str) -> Option<String> {
    if let Some(project) = source.project.clone() {
        return Some(project);
    }
    let mut parts = rel.split('/');
    if parts.next() == Some("projects") {
        return parts.next().map(ToString::to_string);
    }
    None
}

pub(crate) fn db_for(scope: Scope) -> Db {
    match scope {
        Scope::Personal | Scope::Finance => Db::Personal,
        Scope::Global | Scope::Project => Db::Index,
    }
}

pub(crate) fn db_chunks(parsed: &ParsedDoc) -> Vec<db::Chunk> {
    parsed
        .chunks
        .iter()
        .map(|chunk| db::Chunk {
            ordinal: i64::try_from(chunk.ordinal).unwrap_or(i64::MAX),
            heading: if chunk.heading_path.is_empty() {
                None
            } else {
                Some(chunk.heading_path.join(" / "))
            },
            text: chunk.text.clone(),
            start: i64::try_from(parsed.body_offset + chunk.start).ok(),
        })
        .collect()
}

pub(crate) fn keep_in_inbox(rel: &str) -> bool {
    if rel == "proposed-always.md" {
        return true;
    }
    !rel.contains('/')
        && (rel.starts_with("decay-") || rel.starts_with("labeled-"))
        && config::is_note_name(rel)
}

// A drop waiting in inbox is indexed once it is filed under docs/, never in place. The report of
// the filing names private drops, so only the inbox page reads it, line by line
pub(crate) fn skip_vault_path(vault: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(vault) else {
        return false;
    };
    let rel = rel.to_string_lossy().replace('\\', "/");
    if rel == "attachments" || rel.starts_with("attachments/") {
        return true;
    }

    rel.strip_prefix("inbox/")
        .is_some_and(|inside| path.is_file() && (is_label_report(inside) || !keep_in_inbox(inside)))
}

/// `labeled-<date>.md`, which the filing writes. The owner may have a note with a name like it
pub(crate) fn is_label_report(name: &str) -> bool {
    name.strip_prefix("labeled-")
        .and_then(|rest| rest.strip_suffix(".md"))
        .is_some_and(|date| {
            date.len() == 10 && date.bytes().all(|b| b.is_ascii_digit() || b == b'-')
        })
}

/// The title of a note. One nobody named and that holds no day gets the file's own
pub(crate) fn title_of(file: &Path, parsed: &ParsedDoc) -> String {
    let day = if parsed.undated { file_day(file) } else { None };
    match day {
        Some(day) if parsed.body.trim().is_empty() => day,
        Some(day) => title::dated(&day, &parsed.title),
        None => parsed.title.clone(),
    }
}

/// The older of when the file was made and last written, since a copy or a sync makes it anew
pub(crate) fn file_day(file: &Path) -> Option<String> {
    let meta = fs::metadata(file).ok()?;
    let secs = [meta.created().ok(), meta.modified().ok()]
        .into_iter()
        .flatten()
        .filter_map(|at| at.duration_since(UNIX_EPOCH).ok())
        .min()?
        .as_secs();
    title::day_of(&clock::format_utc(secs))
}

fn file_stem(path: &Path) -> Option<String> {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_string)
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs::{self, File};
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, PoisonError};
    use std::time::{Duration, UNIX_EPOCH};

    use super::title_of;
    use crate::parse;

    static PREPARED: Mutex<Vec<(PathBuf, usize)>> = Mutex::new(Vec::new());

    pub(super) fn count_prepare(root: &Path) {
        let mut counts = PREPARED.lock().unwrap_or_else(PoisonError::into_inner);
        match counts.iter_mut().find(|(path, _)| path == root) {
            Some((_, count)) => *count += 1,
            None => counts.push((root.to_path_buf(), 1)),
        }
    }

    /// How many files of the source at `root` went through `prepare`, so a test sees only its own
    pub(crate) fn prepared(root: &Path) -> usize {
        let counts = PREPARED.lock().unwrap_or_else(PoisonError::into_inner);
        counts
            .iter()
            .find(|(path, _)| path == root)
            .map_or(0, |(_, count)| *count)
    }

    #[test]
    fn a_title_with_no_day_gets_the_older_day_of_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Untitled.md");
        fs::write(&file, "x").unwrap();
        let old = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let title = |text: &str| title_of(&file, &parse(&file, text));
        assert_eq!(title("Paint the fence"), "2020-09-13 · Paint the fence");
        assert_eq!(title(""), "2020-09-13");
        assert_eq!(
            title("---\ndate: 2026-12-30\n---\nPaint it"),
            "2026-12-30 · Paint it"
        );
        assert_eq!(title("# Fence\n\nPaint it"), "Fence");
    }
}
