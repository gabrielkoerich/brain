use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::result;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::{
    Note, RELATED_LIMIT, Ref, db_path, doc_ref_id, local_writer, open_db, opens, parse_id,
    read_body, url_for,
};
use crate::config::Config;
use crate::store::acl::{Access, AclDeny};
use crate::store::catalog::Snapshot;
use crate::store::db::Writer;
use crate::store::errors::{BadQuery, DocMissing};
use crate::store::filters::{Filters, filter_sql, source_prefix};
use crate::store::sqlite::Db;
use crate::text::entries::{jaccard, tokens};
use crate::text::scan;
use crate::{
    store::{catalog, vector},
    text::{frontmatter, section},
};

/// The most turns one get returns, so a long session is read in parts
pub const MAX_TURNS: usize = 60;

/// The part of a doc a get returns, the whole body when all three are absent
#[derive(Debug, Default, Clone, Copy)]
pub struct Part<'a> {
    /// A heading's text or a `^id` block
    pub section: Option<&'a str>,
    /// Lines of a note's file, such as 120-180, counted from 1 like a search hit's line
    pub lines: Option<&'a str>,
    /// Turns of a session, such as 40-60, numbered like a search hit's turns
    pub turns: Option<&'a str>,
}

impl<'a> Part<'a> {
    pub fn lines(range: &'a str) -> Self {
        Self {
            lines: Some(range),
            ..Self::default()
        }
    }

    pub fn turns(range: &'a str) -> Self {
        Self {
            turns: Some(range),
            ..Self::default()
        }
    }
}

pub fn get(config: &Config, id: &str) -> Result<Note> {
    get_local(config, id, Part::default())
}

/// `get_part` with the owner's access, on a local index
pub fn get_local(config: &Config, id: &str, part: Part<'_>) -> Result<Note> {
    let writer = local_writer(config)?;
    get_part(config, &writer, id, part, &Access::all())
}

/// The note with only the part `part` names in its body
pub fn get_part(
    config: &Config,
    writer: &Writer,
    id: &str,
    part: Part<'_>,
    access: &Access,
) -> Result<Note> {
    match (given(part.section), given(part.lines), given(part.turns)) {
        (None, None, None) => get_with(config, writer, id, access),
        (Some(section), None, None) => get_section(config, writer, id, section, access),
        (None, Some(lines), None) => {
            let range = parse_range("lines", lines)?;
            let mut note = get_with(config, writer, id, access)?;
            if note.doc_type == "session" {
                return Err(BadQuery(format!(
                    "{} is a session, read its turns with turns, not lines",
                    note.id
                ))
                .into());
            }
            note_lines(&mut note, range)?;
            Ok(note)
        }
        (None, None, Some(turns)) => {
            let range = parse_range("turns", turns)?;
            let mut note = get_with(config, writer, id, access)?;
            if note.doc_type != "session" {
                return Err(BadQuery(format!(
                    "{} is a note, read its lines with lines, not turns",
                    note.id
                ))
                .into());
            }
            session_turns(&mut note, range)?;
            Ok(note)
        }
        _ => Err(BadQuery("pass one of section, lines and turns".into()).into()),
    }
}

fn given(arg: Option<&str>) -> Option<&str> {
    arg.filter(|text| !text.trim().is_empty())
}

/// `first-last` or one number, both counted from 1
fn parse_range(what: &str, text: &str) -> Result<(usize, usize)> {
    let bad = || BadQuery(format!("{what} is a range such as 3-5, not {text}"));
    let (first, last) = text.split_once('-').unwrap_or((text, text));
    let first: usize = first.trim().parse().map_err(|_| bad())?;
    let last: usize = last.trim().parse().map_err(|_| bad())?;
    if first == 0 || last < first {
        return Err(bad().into());
    }
    Ok((first, last))
}

/// Keeps lines `first` to `last` of the file in the body. A range that ends past the last line
/// stops there, and one that starts past it is an error
fn note_lines(note: &mut Note, (first, last): (usize, usize)) -> Result<()> {
    let lines: Vec<&str> = note.body.split_inclusive('\n').collect();
    let total = lines.len();
    if first > total {
        return Err(BadQuery(format!(
            "{} has {total} lines, lines 1-{total} are valid",
            note.id
        ))
        .into());
    }
    let last = last.min(total);
    note.body = lines[first - 1..last].concat();
    note.lines = Some(format!("{first}-{last}"));
    note.total = Some(total);
    Ok(())
}

/// Keeps turns `first` to `last` of the session in the body, at most `MAX_TURNS` of them. A turn
/// starts at a level 2 `## user` or `## assistant` heading, the turns search numbers from 1
fn session_turns(note: &mut Note, (first, last): (usize, usize)) -> Result<()> {
    let starts: Vec<usize> = scan::headings(&note.body)
        .iter()
        .filter(|heading| heading.level == 2 && matches!(heading.text.trim(), "user" | "assistant"))
        .map(|heading| heading.offset)
        .collect();
    let total = starts.len();
    if first > total {
        return Err(BadQuery(format!(
            "{} has {total} turns, turns 1-{total} are valid",
            note.id
        ))
        .into());
    }
    let last = last.min(total).min(first + MAX_TURNS - 1);
    let end = starts.get(last).copied().unwrap_or(note.body.len());
    note.body = note.body[starts[first - 1]..end].to_string();
    note.turns = Some(format!("{first}-{last}"));
    note.total = Some(total);
    Ok(())
}

pub fn get_with(config: &Config, writer: &Writer, id: &str, access: &Access) -> Result<Note> {
    let (db, doc_id) = parse_id(id)?;
    if !access.has_read() || !opens(access, db) {
        return Err(AclDeny.into());
    }
    let index = open_db(config, access, Db::Index)?;
    let personal = open_db(config, access, Db::Personal)?;
    let conn = match db {
        Db::Index => index.as_ref(),
        Db::Personal => personal.as_ref(),
    };
    let Some(conn) = conn else {
        return Err(AclDeny.into());
    };

    let row = conn
        .query_row(
            "SELECT path, title, type, scope, project, status, rev, created, updated
             FROM docs WHERE id = ?",
            [doc_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| DocMissing(id.to_string()))?;
    let (path, title, doc_type, scope, project, status, rev, created, updated) = row;
    if !access.allows_row(&scope, project.as_deref()) {
        return Err(AclDeny.into());
    }

    let mut links = Vec::new();
    let mut broken = Vec::new();
    let mut stmt = conn.prepare_cached("SELECT dst FROM links WHERE src = ? ORDER BY dst")?;
    let dsts = stmt.query_map([doc_id], |row| row.get::<_, String>(0))?;
    for dst in dsts {
        let dst = dst?;
        match parse_id(&dst) {
            Ok((link_db, link_id)) => {
                let Some(target) = (match link_db {
                    Db::Index => index.as_ref(),
                    Db::Personal => personal.as_ref(),
                }) else {
                    continue;
                };
                match seen_ref(target, link_db, link_id, access)? {
                    Seen::Show(reference) => links.push(reference),
                    Seen::Hide => {}
                    Seen::Broken => broken.push(dst),
                }
            }
            Err(_) => broken.push(dst.strip_prefix("broken:").unwrap_or(&dst).to_string()),
        }
    }

    let mut backlinks = Vec::new();
    let dst_id = doc_ref_id(db, doc_id);
    let walked = catalog::installed_at(config);
    for (back_db, back_conn) in [
        (Db::Index, index.as_ref()),
        (Db::Personal, personal.as_ref()),
    ] {
        let Some(back_conn) = back_conn else {
            continue;
        };
        backlinks.extend(match &walked {
            Some(snapshot) => {
                let srcs = snapshot.backlinks(db, doc_id);
                walked_backrefs(back_conn, back_db, &srcs, access)?
            }
            None => backrefs(back_conn, back_db, &dst_id, access)?,
        });
    }

    let body = read_body(config, &path)?;
    let link = cite(&path, None);
    let id = doc_ref_id(db, doc_id);
    writer.log_query(&id, "{\"op\":\"get\"}", 1)?;
    writer.log_use(&path, "get")?;
    Ok(Note {
        id,
        url: url_for(config, &path),
        path,
        title,
        doc_type,
        scope,
        project,
        status,
        rev,
        created,
        updated,
        links,
        broken,
        backlinks,
        body,
        section: None,
        lines: None,
        turns: None,
        total: None,
        cite: link,
    })
}

/// The note with only the heading section or the `^id` block that `section` names in its body
pub fn get_section(
    config: &Config,
    writer: &Writer,
    id: &str,
    section: &str,
    access: &Access,
) -> Result<Note> {
    let mut note = get_with(config, writer, id, access)?;
    let body = frontmatter::body(&note.body);
    let found = section::find(body, section)
        .ok_or_else(|| BadQuery(format!("{} has no section {section}", note.path)))?;
    let name = section.trim().rsplit('#').next().unwrap_or_default().trim();
    let name = if name.starts_with('^') {
        name.to_string()
    } else {
        section::headings(found)
            .first()
            .map_or(name.to_string(), |heading| heading.text.clone())
    };
    note.body = found.to_string();
    note.cite = cite(&note.path, Some(&name));
    note.section = Some(name);
    Ok(note)
}

pub(super) fn cite(path: &str, section: Option<&str>) -> String {
    let path = path.strip_suffix(".md").unwrap_or(path);
    match section {
        Some(section) => format!("[[{path}#{section}]]"),
        None => format!("[[{path}]]"),
    }
}

/// Similar notes for a doc page, from the note's stored vectors or its terms. Nothing here waits
/// on the writer, so a page answers while it embeds a backlog
pub fn similar_with(config: &Config, note: &Note, access: &Access) -> Result<Vec<Similar>> {
    let query = RelatedQuery {
        id: &note.id,
        project: None,
        source: None,
        limit: RELATED_LIMIT + 8,
    };
    let similar = match related(config, &query, access) {
        Ok(found) => found.similar,
        Err(err) if err.downcast_ref::<DocMissing>().is_some() => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut skip = HashSet::from([note.id.clone()]);
    skip.extend(
        note.links
            .iter()
            .chain(&note.backlinks)
            .map(|r| r.id.clone()),
    );
    Ok(similar
        .into_iter()
        .filter(|found| !skip.contains(&found.id))
        .take(RELATED_LIMIT)
        .collect())
}

pub(crate) const RELATED_DEFAULT: usize = 8;

const RELATED_MAX: usize = 50;

#[derive(Debug, Clone)]
pub struct RelatedQuery<'a> {
    pub id: &'a str,
    pub project: Option<&'a str>,
    pub source: Option<&'a str>,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Similar {
    pub id: String,
    pub path: String,
    pub title: String,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Related {
    pub id: String,
    pub linked: Vec<Ref>,
    pub similar: Vec<Similar>,
}

struct Narrow<'a> {
    project: Option<&'a str>,
    prefix: Option<&'a str>,
}

/// The note `related` starts from and what it may see
struct Pool<'a> {
    config: &'a Config,
    index: Option<&'a Connection>,
    personal: Option<&'a Connection>,
    access: &'a Access,
    narrow: &'a Narrow<'a>,
    db: Db,
    doc_id: i64,
    limit: usize,
}

struct DocRow {
    scope: String,
    project: Option<String>,
}

pub fn related(config: &Config, query: &RelatedQuery<'_>, access: &Access) -> Result<Related> {
    let (db, doc_id) = parse_id(query.id)?;
    let prefix = source_prefix(config, query.source)?;
    access.check_filters(None, query.project)?;
    if !access.has_read() || !opens(access, db) {
        return Err(AclDeny.into());
    }
    let limit = query.limit.clamp(1, RELATED_MAX);
    let narrow = Narrow {
        project: query.project,
        prefix: prefix.as_deref(),
    };
    let index = open_db(config, access, Db::Index)?;
    let personal = open_db(config, access, Db::Personal)?;
    let source = match db {
        Db::Index => index.as_ref(),
        Db::Personal => personal.as_ref(),
    };
    let Some(source) = source else {
        return Err(AclDeny.into());
    };
    let Some(row) = load_doc(source, doc_id)? else {
        return Err(DocMissing(query.id.to_string()).into());
    };
    if !access.allows_row(&row.scope, row.project.as_deref()) {
        return Err(AclDeny.into());
    }
    let walked = catalog::installed_at(config);
    let linked = linked_of(
        index.as_ref(),
        personal.as_ref(),
        walked.as_deref(),
        (db, doc_id),
        access,
        &narrow,
    )?;
    let pool = Pool {
        config,
        index: index.as_ref(),
        personal: personal.as_ref(),
        access,
        narrow: &narrow,
        db,
        doc_id,
        limit,
    };
    let similar = similar_of(&pool, source)?;
    Ok(Related {
        id: doc_ref_id(db, doc_id),
        linked,
        similar,
    })
}

fn load_doc(conn: &Connection, doc_id: i64) -> Result<Option<DocRow>> {
    let row = conn
        .query_row(
            "SELECT scope, project FROM docs WHERE id = ?",
            [doc_id],
            |row| {
                Ok(DocRow {
                    scope: row.get(0)?,
                    project: row.get(1)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

fn keep(
    path: &str,
    scope: &str,
    project: Option<&str>,
    access: &Access,
    narrow: &Narrow<'_>,
) -> bool {
    if !access.allows_row(scope, project) {
        return false;
    }
    if let Some(want) = narrow.project
        && project != Some(want)
    {
        return false;
    }
    if let Some(prefix) = narrow.prefix
        && !path.starts_with(prefix)
    {
        return false;
    }
    true
}

/// The notes `(db, doc_id)` links to and the ones that link to it. `snapshot` walks the link graph
/// for the second, without it SQL reads them
fn linked_of(
    index: Option<&Connection>,
    personal: Option<&Connection>,
    snapshot: Option<&Snapshot>,
    (db, doc_id): (Db, i64),
    access: &Access,
    narrow: &Narrow<'_>,
) -> Result<Vec<Ref>> {
    let self_id = doc_ref_id(db, doc_id);
    let mut found = Vec::new();
    let Some(source) = (match db {
        Db::Index => index,
        Db::Personal => personal,
    }) else {
        return Ok(found);
    };
    let mut stmt = source.prepare_cached("SELECT dst FROM links WHERE src = ? ORDER BY dst")?;
    let dsts = stmt.query_map([doc_id], |row| row.get::<_, String>(0))?;
    for dst in dsts {
        let dst = dst?;
        let Ok((link_db, link_id)) = parse_id(&dst) else {
            continue;
        };
        let Some(target) = (match link_db {
            Db::Index => index.as_ref(),
            Db::Personal => personal.as_ref(),
        }) else {
            continue;
        };
        push_visible(
            &mut found, target, link_db, link_id, access, narrow, &self_id,
        )?;
    }
    if let Some(snapshot) = snapshot {
        for (back_db, id, _) in snapshot.backlinks(db, doc_id) {
            let back_conn = match back_db {
                Db::Index => index.as_ref(),
                Db::Personal => personal.as_ref(),
            };
            if let Some(back_conn) = back_conn {
                push_visible(&mut found, back_conn, back_db, id, access, narrow, &self_id)?;
            }
        }
    }
    for (back_db, back_conn) in [
        (Db::Index, index.as_ref()),
        (Db::Personal, personal.as_ref()),
    ] {
        let Some(back_conn) = back_conn.filter(|_| snapshot.is_none()) else {
            continue;
        };
        let mut back = back_conn.prepare_cached(
            "SELECT d.id, d.path, d.title, d.scope, d.project
             FROM links l JOIN docs d ON d.id = l.src
             WHERE l.dst = ?",
        )?;
        let rows = back.query_map([&self_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?;
        for row in rows {
            let (id, path, title, scope, project) = row?;
            let reference = doc_ref_id(back_db, id);
            if reference == self_id || !keep(&path, &scope, project.as_deref(), access, narrow) {
                continue;
            }
            found.push(Ref {
                id: reference,
                path,
                title,
                kind: None,
            });
        }
    }
    found.sort_by(|a, b| a.id.cmp(&b.id));
    found.dedup_by(|a, b| a.id == b.id);
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}

fn push_visible(
    found: &mut Vec<Ref>,
    conn: &Connection,
    db: Db,
    doc_id: i64,
    access: &Access,
    narrow: &Narrow<'_>,
    self_id: &str,
) -> Result<()> {
    let row = conn
        .query_row(
            "SELECT path, title, scope, project FROM docs WHERE id = ?",
            [doc_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((path, title, scope, project)) = row else {
        return Ok(());
    };
    let id = doc_ref_id(db, doc_id);
    if id == self_id || !keep(&path, &scope, project.as_deref(), access, narrow) {
        return Ok(());
    }
    found.push(Ref {
        id,
        path,
        title,
        kind: None,
    });
    Ok(())
}

fn similar_of(pool: &Pool<'_>, source: &Connection) -> Result<Vec<Similar>> {
    let narrow = pool.narrow;
    let filters = Filters {
        project: narrow.project.map(str::to_string),
        source: narrow
            .prefix
            .map(|prefix| prefix.trim_end_matches('/').to_string()),
        limit: pool.limit,
        // A note's similar list is a search nobody typed, so it names no agent
        hide_agents: pool.config.hidden_agents(),
        ..Filters::default()
    };
    let chunks = chunk_rows(source, pool.doc_id)?;
    let ids: Vec<i64> = chunks.iter().map(|(id, _)| *id).collect();
    let stored = vector::chunk_vectors(&db_path(pool.config, pool.db), &ids)?;
    if !stored.is_empty() {
        let vectors: Vec<&[i8]> = ids
            .iter()
            .filter_map(|id| stored.get(id).map(Vec::as_slice))
            .collect();
        return similar_by_vector(pool, &vectors, &filters);
    }
    // Token overlap covers a note the embedder has not reached yet
    let text = chunks
        .iter()
        .map(|(_, text)| text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    similar_by_tokens(pool, &text, &filters)
}

fn chunk_rows(conn: &Connection, doc_id: i64) -> Result<Vec<(i64, String)>> {
    let mut stmt =
        conn.prepare_cached("SELECT id, text FROM chunks WHERE doc_id = ? ORDER BY ordinal")?;
    let rows = stmt.query_map([doc_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn similar_by_vector(
    pool: &Pool<'_>,
    vectors: &[&[i8]],
    filters: &Filters,
) -> Result<Vec<Similar>> {
    let (index, personal) = (pool.index, pool.personal);
    // The note's own chunks come back first, so they get room of their own
    let k = (pool.limit * 5).max(50) + vectors.len();
    let mut best: HashMap<(Db, i64), f64> = HashMap::new();
    for (hit_db, path) in opened_paths(pool.config, index, personal) {
        let Some(hits) = vector::knn_any(&path, vectors, filters, pool.access, k)? else {
            continue;
        };
        let Some(conn) = (match hit_db {
            Db::Index => index.as_ref(),
            Db::Personal => personal.as_ref(),
        }) else {
            continue;
        };
        for hit in hits {
            if hit.score <= 0.0 {
                continue;
            }
            let Some(found_id) = chunk_doc(conn, hit.chunk_id)? else {
                continue;
            };
            if hit_db == pool.db && found_id == pool.doc_id {
                continue;
            }
            let score = f64::from(hit.score);
            let slot = best.entry((hit_db, found_id)).or_insert(score);
            if score > *slot {
                *slot = score;
            }
        }
    }
    ranked(pool, best)
}

/// Notes the token fallback scores, picked by keyword search on the note's most frequent terms
const TOKEN_CANDIDATES: usize = 200;

/// Frequent terms examined, then filtered by rarity down to `TOKEN_TERMS`
const TOKEN_CANDIDATE_TERMS: usize = 64;

const TOKEN_TERMS: usize = 16;

/// A term in more chunks than this is a common word. It would match most of the index, and the
/// ranking would score and sort all of it before the limit
pub(super) const TOKEN_TERM_CAP: usize = 200;

/// The cap stops growing here, so a lookup on a large index reads at most this many rows
const TOKEN_TERM_CAP_MAX: usize = 1000;

fn similar_by_tokens(pool: &Pool<'_>, text: &str, filters: &Filters) -> Result<Vec<Similar>> {
    let source_tokens = tokens(text);
    let terms = top_terms(text, TOKEN_CANDIDATE_TERMS);
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let (index, personal) = (pool.index, pool.personal);
    let mut best: HashMap<(Db, i64), f64> = HashMap::new();
    for (hit_db, conn) in [
        (Db::Index, index.as_ref()),
        (Db::Personal, personal.as_ref()),
    ] {
        let Some(conn) = conn else {
            continue;
        };
        // max(id) only grows as edits replace chunks, so the real count sets the cap
        let chunk_count: i64 =
            conn.query_row("SELECT count(*) FROM chunks", [], |row| row.get(0))?;
        let cap = (usize::try_from(chunk_count).unwrap_or(0) / 20)
            .clamp(TOKEN_TERM_CAP, TOKEN_TERM_CAP_MAX);
        let rare = rare_terms(conn, &terms, cap, TOKEN_TERMS)?;
        if rare.is_empty() {
            continue;
        }
        let word = fts_join(&rare.join(" "), 1, " OR ");
        let (mut clauses, mut args) = filter_sql(filters, pool.access);
        if hit_db == pool.db {
            clauses.push_str(" AND d.id != ?");
            args.push(pool.doc_id.to_string());
        }
        args.insert(0, word);
        let sql = format!(
            "SELECT DISTINCT c.doc_id FROM chunks_fts
             JOIN chunks c ON c.id = chunks_fts.rowid
             JOIN docs d ON d.id = c.doc_id
             WHERE chunks_fts MATCH ?{clauses}
             ORDER BY rank LIMIT {TOKEN_CANDIDATES}"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let ids = stmt
            .query_map(rusqlite::params_from_iter(args), |row| row.get::<_, i64>(0))?
            .collect::<result::Result<Vec<_>, _>>()?;
        for id in ids {
            let chunks = chunk_rows(conn, id)?;
            let text = chunks
                .iter()
                .map(|(_, text)| text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let score = jaccard(&source_tokens, &tokens(&text));
            if score > 0.0 {
                best.insert((hit_db, id), score);
            }
        }
    }
    ranked(pool, best)
}

/// The first `keep` terms found in at most `cap` chunks. Each lookup reads `cap + 1` rows at most
fn rare_terms(conn: &Connection, terms: &[String], cap: usize, keep: usize) -> Result<Vec<String>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT count(*) FROM (SELECT 1 FROM chunks_fts WHERE chunks_fts MATCH ? LIMIT {})",
        cap + 1
    ))?;
    let mut rare = Vec::new();
    for term in terms {
        if rare.len() >= keep {
            break;
        }
        let frequency: i64 = stmt.query_row([fts_join(term, 1, "")], |row| row.get(0))?;
        if usize::try_from(frequency).is_ok_and(|frequency| frequency <= cap) {
            rare.push(term.clone());
        }
    }
    Ok(rare)
}

/// The `n` most frequent tokens of `text`, ties broken by the token, so a query is stable
fn top_terms(text: &str, n: usize) -> Vec<String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for token in text
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|token| token.chars().count() >= 4)
    {
        *counts.entry(token.to_lowercase()).or_default() += 1;
    }
    let mut ranked: Vec<(String, usize)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.into_iter().take(n).map(|(term, _)| term).collect()
}

fn ranked(pool: &Pool<'_>, best: HashMap<(Db, i64), f64>) -> Result<Vec<Similar>> {
    let (index, personal, access, narrow) = (pool.index, pool.personal, pool.access, pool.narrow);
    let mut found = Vec::new();
    for ((db, doc_id), score) in best {
        let Some(conn) = (match db {
            Db::Index => index.as_ref(),
            Db::Personal => personal.as_ref(),
        }) else {
            continue;
        };
        let row = conn
            .query_row(
                "SELECT path, title, scope, project FROM docs WHERE id = ?",
                [doc_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((path, title, scope, project)) = row else {
            continue;
        };
        if !keep(&path, &scope, project.as_deref(), access, narrow) {
            continue;
        }
        found.push(Similar {
            id: doc_ref_id(db, doc_id),
            path,
            title,
            score,
        });
    }
    found.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.path.cmp(&b.path))
    });
    found.truncate(pool.limit);
    Ok(found)
}

fn opened_paths(
    config: &Config,
    index: Option<&Connection>,
    personal: Option<&Connection>,
) -> Vec<(Db, PathBuf)> {
    let mut out = Vec::new();
    if index.is_some() {
        out.push((Db::Index, db_path(config, Db::Index)));
    }
    if personal.is_some() {
        out.push((Db::Personal, db_path(config, Db::Personal)));
    }
    out
}

fn chunk_doc(conn: &Connection, chunk_id: i64) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT doc_id FROM chunks WHERE id = ?",
            [chunk_id],
            |row| row.get(0),
        )
        .optional()?)
}

fn fts_join(query: &str, min_len: usize, sep: &str) -> String {
    query
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|token| token.chars().count() >= min_len)
        .map(|token| format!("\"{token}\""))
        .collect::<Vec<_>>()
        .join(sep)
}

enum Seen {
    Show(Ref),
    Hide,
    Broken,
}

fn seen_ref(conn: &Connection, db: Db, doc_id: i64, access: &Access) -> Result<Seen> {
    let row = conn
        .query_row(
            "SELECT path, title, scope, project FROM docs WHERE id = ?",
            [doc_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((path, title, scope, project)) = row else {
        return Ok(Seen::Broken);
    };
    if !access.allows_row(&scope, project.as_deref()) {
        return Ok(Seen::Hide);
    }
    Ok(Seen::Show(Ref {
        id: doc_ref_id(db, doc_id),
        path,
        title,
        kind: None,
    }))
}

pub(crate) const BACKREFS: &str = "SELECT d.id, d.path, d.title, d.scope, d.project, l.kind
     FROM links l JOIN docs d ON d.id = l.src
     WHERE l.dst = ? ORDER BY d.path";

fn backrefs(conn: &Connection, db: Db, dst: &str, access: &Access) -> Result<Vec<Ref>> {
    let mut stmt = conn.prepare(BACKREFS)?;
    let rows = stmt.query_map([dst], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, String>(5)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, path, title, scope, project, kind) = row?;
        if access.allows_row(&scope, project.as_deref()) {
            out.push(Ref {
                id: doc_ref_id(db, id),
                path,
                title,
                kind: (kind == "embed").then_some(kind),
            });
        }
    }
    Ok(out)
}

/// Like `backrefs`, for the sources the link graph found: each one in `db` that `access` reads
fn walked_backrefs(
    conn: &Connection,
    db: Db,
    srcs: &[(Db, i64, bool)],
    access: &Access,
) -> Result<Vec<Ref>> {
    let mut stmt =
        conn.prepare_cached("SELECT path, title, scope, project FROM docs WHERE id = ?1")?;
    let mut out = Vec::new();
    for (src_db, id, embed) in srcs {
        if *src_db != db {
            continue;
        }

        let row = stmt
            .query_row([id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .optional()?;
        let Some((path, title, scope, project)) = row else {
            continue;
        };
        if access.allows_row(&scope, project.as_deref()) {
            out.push(Ref {
                id: doc_ref_id(db, *id),
                path,
                title,
                kind: embed.then(|| "embed".to_string()),
            });
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}
