use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::{fs, slice};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};

use crate::config::Config;
use crate::read::context::{Recent, check_project, note_body, recent_sessions};
use crate::read::search::{Hit, Note, hidden_agents};
use crate::read::since::{Change, recent};
use crate::store::acl::Access;
use crate::store::filters::{hide_sql, no_reviews_sql};
use crate::store::sqlite::{Db, open_granted};
use crate::text::marks::REVIEW_TYPE;
use crate::text::operators::DocFilter;
use crate::text::props::{PropType, Schema};
use crate::vault::inbox::UPLOADS;
use crate::{
    read::tree,
    store::index,
    text::{frontmatter, meta, operators, props},
};

const PROJECT_CHANGES: usize = 10;
const PROJECT_SESSIONS: usize = 5;
const LABEL_REPORTS: usize = 7;
pub(crate) const REVIEWS_PAGE: usize = 30;

/// The values the search filters offer, read from the rows the caller can see
#[derive(Debug, Default)]
pub(crate) struct Facets {
    pub projects: Vec<String>,
    pub sources: Vec<String>,
    pub types: Vec<String>,
    pub scopes: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct Item {
    pub id: String,
    pub path: String,
    pub title: String,
    pub body: String,
    /// The `updated` date, or `created` when the note has none
    pub updated: Option<String>,
}

#[derive(Debug)]
pub(crate) struct Topic {
    pub name: String,
    pub compiled: Option<Item>,
    pub entries: Option<Item>,
}

#[derive(Debug)]
pub(crate) struct Project {
    pub name: String,
    pub rules: Vec<Item>,
    pub memory_index: Option<Item>,
    pub memory: Vec<Item>,
    pub learnings: Vec<Topic>,
    pub handoff: Option<Item>,
    /// The newest sessions first
    pub sessions: Vec<Recent>,
    pub changes: Vec<Change>,
}

#[derive(Debug, Default)]
pub(crate) struct Inbox {
    /// `None` for a client, since a file that waits has no scope yet
    pub waiting: Option<Vec<String>>,
    /// Lines of the `labeled-<date>.md` reports, newest report first
    pub filed: Vec<String>,
}

struct DocRow {
    id: String,
    path: String,
    title: String,
    name: Option<String>,
    doc_type: String,
    updated: Option<String>,
}

pub(crate) fn facets(config: &Config, access: &Access) -> Result<Facets> {
    let conns = open_granted(config, access)?;
    let (grant, args) = access.sql();
    let mut out = Facets {
        sources: config
            .indexed_sources()
            .into_iter()
            .map(|source| source.name)
            .collect(),
        ..Facets::default()
    };
    for (column, list) in [
        ("project", &mut out.projects),
        ("type", &mut out.types),
        ("scope", &mut out.scopes),
    ] {
        let sql =
            format!("SELECT DISTINCT d.{column} FROM docs d WHERE d.{column} IS NOT NULL{grant}");
        for (_, conn) in &conns {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(&args), |row| {
                row.get::<_, String>(0)
            })?;
            for row in rows {
                list.push(row?);
            }
        }
        list.sort();
        list.dedup();
    }
    out.sources.sort();
    out.sources.dedup();
    Ok(out)
}

pub(crate) fn project(config: &Config, name: &str, access: &Access) -> Result<Project> {
    check_project(name)?;
    access.check_filters(None, Some(name))?;
    let conns = open_granted(config, access)?;
    let rows = project_rows(&conns, name, access)?;

    let mut rules = Vec::new();
    let mut memory = Vec::new();
    let mut memory_index = None;
    let mut handoff = None;
    let mut topics: BTreeMap<String, Topic> = BTreeMap::new();
    for (row, always) in rows {
        let lower = row.path.to_ascii_lowercase();
        if always {
            rules.push(item(config, row)?);
        } else if row.doc_type == "handoff" || lower.ends_with("/handoff.md") {
            if handoff.is_none() {
                handoff = Some(item(config, row)?);
            }
        } else if let Some((_, rest)) = row.path.split_once("/learnings/") {
            let (topic, file) = match rest.split_once('/') {
                Some((topic, file)) => (topic.to_string(), file.to_ascii_lowercase()),
                None => (rest.trim_end_matches(".md").to_string(), "readme.md".into()),
            };
            let slot = topics.entry(topic.clone()).or_insert(Topic {
                name: topic,
                compiled: None,
                entries: None,
            });
            match file.as_str() {
                "readme.md" => slot.compiled = Some(item(config, row)?),
                "entries.md" => slot.entries = Some(item_without_body(row)),
                _ => {}
            }
        } else if lower.contains("/memory/") || lower.ends_with("/memory.md") {
            if memory_index.is_none() && is_memory_index(&row) {
                memory_index = Some(item(config, row)?);
            } else {
                memory.push(item(config, row)?);
            }
        }
    }
    let changes = recent(config, Some(name), None, PROJECT_CHANGES, access)?;
    // The page shows the rest without this section rather than fail
    let sessions = recent_sessions(config, name, access, PROJECT_SESSIONS).unwrap_or_else(|err| {
        eprintln!("ui project: recent sessions: {err:#}");
        Vec::new()
    });
    Ok(Project {
        name: name.to_string(),
        rules,
        memory_index,
        memory,
        learnings: topics.into_values().collect(),
        handoff,
        sessions,
        changes,
    })
}

/// Session reviews with their text, the newest first, from `skip` on, and whether older ones follow
pub(crate) fn reviews(
    config: &Config,
    access: &Access,
    project: Option<&str>,
    skip: usize,
) -> Result<(Vec<Item>, bool)> {
    let (grant, grant_args) = access.sql();
    let mut args: Vec<String> = project.map(str::to_string).into_iter().collect();
    args.extend(grant_args);
    // SQLite refuses a limit past `i64::MAX`, and `skip` comes from the URL
    let limit = i64::try_from(skip.saturating_add(REVIEWS_PAGE + 1)).unwrap_or(i64::MAX);
    let sql =
        format!(
        "SELECT d.id, d.path, d.title, d.name, d.type, coalesce(d.created, d.updated) FROM docs d
         WHERE d.type = '{REVIEW_TYPE}' AND d.status IN ('active', 'stale'){}{grant}
         ORDER BY coalesce(d.created, d.updated) DESC, d.id DESC LIMIT {limit}",
        if project.is_some() { " AND d.project = ?" } else { "" }
    );
    let mut rows = Vec::new();
    for (db, conn) in open_granted(config, access)? {
        let mut stmt = conn.prepare(&sql)?;
        let found = stmt.query_map(rusqlite::params_from_iter(&args), |row| {
            Ok(DocRow {
                id: format!("{}:{}", db.as_str(), row.get::<_, i64>(0)?),
                path: row.get(1)?,
                title: row.get(2)?,
                name: row.get(3)?,
                doc_type: row.get(4)?,
                updated: row.get(5)?,
            })
        })?;
        for row in found {
            rows.push(row?);
        }
    }
    rows.sort_by(|a, b| b.updated.cmp(&a.updated));
    let older = rows.len() > skip.saturating_add(REVIEWS_PAGE);
    let items = rows
        .into_iter()
        .skip(skip)
        .take(REVIEWS_PAGE)
        // A file that went since it was indexed leaves the page its other reviews
        .filter_map(|row| item(config, row).ok())
        .collect();
    Ok((items, older))
}

/// Files that wait in the vault inbox, and where the labeler filed the recent ones
pub(crate) fn inbox(config: &Config, access: &Access) -> Result<Inbox> {
    let dir = config.vault.join("inbox");
    let mut out = Inbox {
        waiting: access.is_owner().then(Vec::new),
        filed: Vec::new(),
    };
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(out),
        Err(err) => return Err(err).with_context(|| format!("read {}", dir.display())),
    };
    let mut reports = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }

        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }

        if index::is_label_report(&name) {
            reports.push(name);
        } else if let Some(waiting) = &mut out.waiting
            && !index::keep_in_inbox(&name)
        {
            waiting.push(name);
        }
    }
    if let Some(waiting) = &mut out.waiting {
        for (folder, _) in UPLOADS {
            for entry in fs::read_dir(dir.join(folder)).into_iter().flatten() {
                let name = entry?.file_name().to_string_lossy().into_owned();
                if !name.starts_with('.') {
                    waiting.push(name);
                }
            }
        }
        waiting.sort();
    }
    reports.sort();
    for name in reports.iter().rev().take(LABEL_REPORTS) {
        let text = fs::read_to_string(dir.join(name))?;
        let mut lines: Vec<_> = text
            .lines()
            .filter_map(|line| line.strip_prefix("- "))
            .filter(|line| access.is_owner() || line.contains(", scope "))
            .filter(|line| label_scopes(line).all(|scope| access.allows_row(scope, None)))
            .map(str::to_string)
            .collect();
        lines.reverse();
        out.filed.extend(lines);
    }
    Ok(out)
}

/// A report line reads `<file>: topic <t>, scope <s>, ...`. A file name can hold the same words, so
/// every scope the line names counts
fn label_scopes(line: &str) -> impl Iterator<Item = &str> {
    line.split(", scope ")
        .skip(1)
        .map(|rest| rest.split(',').next().unwrap_or_default())
}

fn project_rows(
    conns: &[(Db, Connection)],
    name: &str,
    access: &Access,
) -> Result<Vec<(DocRow, bool)>> {
    let (grant, grant_args) = access.sql();
    let sql = format!(
        "SELECT d.id, d.path, d.title, d.name, d.type, d.always, coalesce(d.updated, d.created)
         FROM docs d
         WHERE d.project = ? AND d.status IN ('active', 'stale')
         AND d.type != 'session'{grant}
         ORDER BY d.path"
    );
    let mut args = vec![name.to_string()];
    args.extend(grant_args);
    let mut out = Vec::new();
    for (db, conn) in conns {
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(&args), |row| {
            Ok((
                DocRow {
                    id: format!("{}:{}", db.as_str(), row.get::<_, i64>(0)?),
                    path: row.get(1)?,
                    title: row.get(2)?,
                    name: row.get(3)?,
                    doc_type: row.get(4)?,
                    updated: row.get(6)?,
                },
                row.get::<_, bool>(5)?,
            ))
        })?;
        for row in rows {
            out.push(row?);
        }
    }
    out.sort_by(|left, right| left.0.path.cmp(&right.0.path));
    Ok(out)
}

fn item(config: &Config, row: DocRow) -> Result<Item> {
    let body = note_body(config, &row.path)?;
    Ok(Item {
        body,
        ..item_without_body(row)
    })
}

fn item_without_body(row: DocRow) -> Item {
    Item {
        id: row.id,
        path: row.path,
        title: row.title,
        body: String::new(),
        updated: row.updated,
    }
}

fn is_memory_index(row: &DocRow) -> bool {
    let name = row.name.as_deref().unwrap_or("");
    if name.eq_ignore_ascii_case("memory") || name.eq_ignore_ascii_case("index") {
        return true;
    }
    let path = row.path.to_ascii_lowercase();
    path.ends_with("/memory.md") || path.ends_with("/memory/index.md")
}

/// A tag with the number of notes that carry it or a tag nested under it
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TagCount {
    pub tag: String,
    pub count: usize,
}

const TAG_COLUMNS: usize = 8;
/// Keys every note has or the page already shows, left out of a tag page without a schema
const PLAIN_KEYS: [&str; 9] = [
    "title", "name", "type", "scope", "project", "status", "tags", "aliases", "source",
];

/// Every tag the viewer's notes carry, with each parent of a nested tag, sorted by name
pub(crate) fn tags(config: &Config, access: &Access) -> Result<Vec<TagCount>> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for tags in tag_rows(config, access)? {
        let mut seen = BTreeSet::new();
        for tag in tags {
            seen.extend(props::ancestors(&tag));
        }
        for tag in seen {
            *counts.entry(tag).or_default() += 1;
        }
    }
    Ok(counts
        .into_iter()
        .map(|(tag, count)| TagCount { tag, count })
        .collect())
}

fn tag_rows(config: &Config, access: &Access) -> Result<Vec<Vec<String>>> {
    let (grant, args) = access.sql();
    let sql = format!(
        "SELECT group_concat(t.tag, char(10)) FROM doc_tags t JOIN docs d ON d.id = t.doc_id
         WHERE d.status != 'archived' AND d.type != 'session'{grant} GROUP BY d.id"
    );
    let mut out = Vec::new();
    for (_, conn) in open_granted(config, access)? {
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(&args), |row| {
            row.get::<_, String>(0)
        })?;
        for row in rows {
            out.push(row?.split('\n').map(str::to_string).collect());
        }
    }
    Ok(out)
}

/// A note on a tag page, with its properties
#[derive(Debug, Clone)]
pub(crate) struct TaggedNote {
    pub id: String,
    pub title: String,
    pub path: String,
    pub props: serde_json::Map<String, serde_json::Value>,
}

/// The notes under one tag, and the columns its page shows
#[derive(Debug, Clone)]
pub(crate) struct Tagged {
    pub tag: String,
    pub columns: Vec<(String, Option<PropType>)>,
    /// The id of the schema note, when the tag has one the viewer can read
    pub schema: Option<String>,
    pub notes: Vec<TaggedNote>,
}

/// Notes tagged `tag` or a tag nested under it. The columns come from `schemas/<tag>.md` when
/// the viewer can read it, or else from the keys the notes use most
pub(crate) fn tagged(config: &Config, access: &Access, tag: &str) -> Result<Tagged> {
    let tag = meta::normalize_tag(tag).unwrap_or_default();
    let conns = open_granted(config, access)?;
    let (grant, grant_args) = access.sql();
    let sql = tree::renumber(
        &format!(
            "SELECT d.id, d.title, d.path, d.props FROM docs d
             WHERE d.status != 'archived' AND d.type != 'session'
             AND EXISTS (SELECT 1 FROM doc_tags t WHERE t.doc_id = d.id AND (t.tag = ?1 OR t.tag LIKE ?2 ESCAPE '\\')){grant}
             ORDER BY d.title, d.path"
        ),
        3,
    );
    let schema_sql = tree::renumber(
        &format!(
            "SELECT d.id, d.path, d.props FROM docs d WHERE d.path LIKE ?1 ESCAPE '\\'{grant}"
        ),
        2,
    );
    let mut notes = Vec::new();
    let mut schema: Option<(String, String, Schema)> = None;
    for (db, conn) in &conns {
        let mut args = vec![tag.clone(), format!("{}/%", like_escape(&tag))];
        args.extend(grant_args.iter().cloned());
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(&args), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (id, title, path, props) = row?;
            notes.push(TaggedNote {
                id: format!("{}:{id}", db.as_str()),
                title,
                path,
                props: object(&props),
            });
        }

        let mut args = vec![format!("%/schemas/{}.md", like_escape(&tag))];
        args.extend(grant_args.iter().cloned());
        let mut stmt = conn.prepare(&schema_sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(&args), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (id, path, props) = row?;
            if props::schema_tag(&path).as_deref() != Some(tag.as_str()) {
                continue;
            }

            // The vault's schema wins over one in another source
            let rank = |path: &str| (!path.starts_with("vault/"), path.to_string());
            if schema
                .as_ref()
                .is_none_or(|(_, seen, _)| rank(&path) < rank(seen))
            {
                let parsed = Schema::of(&object(&props));
                schema = Some((format!("{}:{id}", db.as_str()), path, parsed));
            }
        }
    }
    notes.sort_by(|a, b| a.title.cmp(&b.title).then_with(|| a.path.cmp(&b.path)));
    let columns = if let Some((_, _, schema)) = &schema {
        schema.page_columns()
    } else {
        let mut used: BTreeMap<&str, usize> = BTreeMap::new();
        for note in &notes {
            for key in note.props.keys() {
                if !PLAIN_KEYS.contains(&key.as_str()) {
                    *used.entry(key).or_default() += 1;
                }
            }
        }
        let mut used: Vec<(&str, usize)> = used.into_iter().collect();
        used.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        used.into_iter()
            .take(TAG_COLUMNS)
            .map(|(key, _)| (key.to_string(), None))
            .collect()
    };
    Ok(Tagged {
        tag,
        columns,
        schema: schema.map(|(id, _, _)| id),
        notes,
    })
}

fn object(json: &str) -> serde_json::Map<String, serde_json::Value> {
    match serde_json::from_str(json) {
        Ok(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    }
}

/// One row of the search dropdown and the results page
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Row {
    pub id: String,
    pub title: String,
    pub path: String,
    pub doc_type: String,
    pub project: Option<String>,
    pub snippet: String,
}

impl From<&Hit> for Row {
    fn from(hit: &Hit) -> Self {
        Self {
            id: hit.id.clone(),
            title: hit.title.clone(),
            path: hit.path.clone(),
            doc_type: hit.doc_type.clone(),
            project: hit.project.clone(),
            snippet: hit.snippet.clone(),
        }
    }
}

pub(crate) const COMPLETE_LIMIT: usize = 8;
const SNIPPET_CHARS: usize = 140;
pub(crate) const CONTEXT_CHARS: usize = 160;
const MENTION_LIMIT: usize = 10;
const BACKLINK_LIMIT: usize = 50;

/// Titles and paths that hold the query first, then notes whose text has every word. Keyword
/// only, so the dropdown never waits on the embedder
pub(crate) fn complete(config: &Config, access: &Access, query: &str) -> Result<Vec<Row>> {
    // Operators narrow the docs in SQL, and what is left of the query is matched as before
    let parsed = operators::parse(query);
    let narrowed = parsed.narrows();
    let (text, doc) = if narrowed {
        (parsed.plain(), parsed.doc_filter())
    } else {
        (query.to_string(), DocFilter::default())
    };
    let query = text.trim();
    if query.is_empty() && !narrowed {
        return Ok(Vec::new());
    }

    let conns = open_granted(config, access)?;
    let (grant, grant_args) = access.sql();
    // A configured agent's stream is no note to jump to, unless the query names the agent
    let (hide, hide_args) = hide_sql(&hidden_agents(config, &parsed));
    let reviews = if parsed.names_reviews() {
        String::new()
    } else {
        no_reviews_sql()
    };
    let grant = format!("{grant}{}{hide}{reviews}", doc.clauses);
    let grant_args: Vec<String> = grant_args
        .into_iter()
        .chain(doc.args)
        .chain(hide_args)
        .collect();
    let like = format!("%{}%", like_escape(query));
    let prefix = format!("{}%", like_escape(query));
    let titles = tree::renumber(
        &format!(
            "SELECT d.id, d.title, d.path, d.type, d.project FROM docs d
             WHERE (d.title LIKE ?1 ESCAPE '\\' OR d.path LIKE ?1 ESCAPE '\\'
                    OR EXISTS (SELECT 1 FROM json_each(d.aliases) a WHERE a.value LIKE ?1 ESCAPE '\\'))
             AND d.status != 'archived'{grant}
             ORDER BY d.title LIKE ?2 ESCAPE '\\' DESC, d.title LIKE ?1 ESCAPE '\\' DESC,
                      d.type = 'session', length(d.path)
             LIMIT {COMPLETE_LIMIT}"
        ),
        3,
    );
    let mut out: Vec<Row> = Vec::new();
    // The first chunk of a note cannot answer a line, section or task check
    for (db, conn) in conns.iter().filter(|_| !parsed.checks_chunks()) {
        let mut args = vec![like.clone(), prefix.clone()];
        args.extend(grant_args.iter().cloned());
        let mut stmt = conn.prepare(&titles)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(&args), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?;
        for row in rows {
            let (id, title, path, doc_type, project) = row?;
            let first: Option<String> = conn
                .query_row(
                    "SELECT text FROM chunks WHERE doc_id = ? ORDER BY ordinal LIMIT 1",
                    [id],
                    |row| row.get(0),
                )
                .optional()?;
            out.push(Row {
                id: format!("{}:{id}", db.as_str()),
                title,
                path,
                doc_type,
                project,
                snippet: excerpt(&first.unwrap_or_default(), &terms(query), SNIPPET_CHARS),
            });
        }
    }
    out.truncate(COMPLETE_LIMIT);
    if out.len() >= COMPLETE_LIMIT {
        return Ok(out);
    }

    // Each word as a prefix, so the dropdown matches while the last word is half typed
    let words = terms(query);
    if words.is_empty() {
        return Ok(out);
    }
    let fts = words
        .iter()
        .map(|word| format!("\"{word}\"*"))
        .collect::<Vec<_>>()
        .join(" ");
    let text = tree::renumber(
        &format!(
            "SELECT d.id, d.title, d.path, d.type, d.project, c.text, c.heading
             FROM chunks_fts JOIN chunks c ON c.id = chunks_fts.rowid JOIN docs d ON d.id = c.doc_id
             WHERE chunks_fts MATCH ?1 AND d.status != 'archived'{grant}
             ORDER BY d.type = 'session', rank LIMIT 40"
        ),
        2,
    );
    for (db, conn) in &conns {
        let mut args = vec![fts.clone()];
        args.extend(grant_args.iter().cloned());
        let mut stmt = conn.prepare(&text)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(&args), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        })?;
        for row in rows {
            let (id, title, path, doc_type, project, chunk, heading) = row?;
            let id = format!("{}:{id}", db.as_str());
            if out.iter().any(|seen| seen.id == id) {
                continue;
            }

            if narrowed && !parsed.keeps(heading.as_deref(), &chunk) {
                continue;
            }

            out.push(Row {
                id,
                title,
                path,
                doc_type,
                project,
                snippet: excerpt(&chunk, &words, SNIPPET_CHARS),
            });
            if out.len() >= COMPLETE_LIMIT {
                return Ok(out);
            }
        }
    }
    Ok(out)
}

/// A note that names another, with the text around the name
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Mention {
    pub id: String,
    pub title: String,
    pub path: String,
    pub context: String,
    /// The words in `context` that name the note
    pub marks: Vec<String>,
    /// The note shows this one inside it with `![[...]]`
    pub embed: bool,
}

/// The words a note goes by in another note's text: its file name and its title
pub(crate) fn names(path: &str, title: &str) -> Vec<String> {
    let stem = path
        .rsplit('/')
        .next()
        .unwrap_or(path)
        .trim_end_matches(".md");
    let mut out = vec![stem.to_string()];
    if !title.trim().is_empty() && !title.eq_ignore_ascii_case(stem) {
        out.push(title.trim().to_string());
    }
    out
}

/// The text around the first place each backlink names the note
pub(crate) fn backlinks(config: &Config, note: &Note) -> Vec<Mention> {
    let mut names = names(&note.path, &note.title);
    names.extend(frontmatter::split_and_parse(&note.body).0.aliases);
    note.backlinks
        .iter()
        .take(BACKLINK_LIMIT)
        .map(|link| {
            // A source file that went missing still lists its link, with no context
            let body = note_body(config, &link.path).unwrap_or_default();
            Mention {
                id: link.id.clone(),
                title: link.title.clone(),
                path: link.path.clone(),
                context: excerpt(&body, &names, CONTEXT_CHARS),
                marks: names.clone(),
                embed: link.kind.as_deref() == Some("embed"),
            }
        })
        .collect()
}

/// Notes whose text holds the title as a phrase but do not link to the note. Sessions are left
/// out, they name everything
pub(crate) fn mentions(config: &Config, access: &Access, note: &Note) -> Result<Vec<Mention>> {
    let words = terms(&note.title);
    if note.title.trim().chars().count() < 4 || words.is_empty() {
        return Ok(Vec::new());
    }

    let phrase = format!("\"{}\"", words.join(" "));
    let conns = open_granted(config, access)?;
    let (grant, grant_args) = access.sql();
    let sql = tree::renumber(
        &format!(
            "SELECT d.id, d.title, d.path, c.text
             FROM chunks_fts JOIN chunks c ON c.id = chunks_fts.rowid JOIN docs d ON d.id = c.doc_id
             WHERE chunks_fts MATCH ?1 AND d.type != 'session' AND d.status != 'archived'{grant}
             ORDER BY rank LIMIT 60"
        ),
        2,
    );
    let mut out: Vec<Mention> = Vec::new();
    for (db, conn) in &conns {
        let mut args = vec![phrase.clone()];
        args.extend(grant_args.iter().cloned());
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(&args), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (id, title, path, text) = row?;
            let id = format!("{}:{id}", db.as_str());
            if id == note.id
                || note.backlinks.iter().any(|link| link.id == id)
                || out.iter().any(|seen| seen.id == id)
            {
                continue;
            }
            out.push(Mention {
                id,
                title,
                path,
                context: excerpt(&text, slice::from_ref(&note.title), CONTEXT_CHARS),
                marks: vec![note.title.clone()],
                embed: false,
            });
            if out.len() >= MENTION_LIMIT {
                return Ok(out);
            }
        }
    }
    Ok(out)
}

/// The words of a query, without the characters FTS5 and LIKE treat as syntax
pub(crate) fn terms(query: &str) -> Vec<String> {
    query
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

fn like_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// About `width` characters of `text` on one line, around the first place one of `needles`
/// appears, or the start of the text when none does
pub(crate) fn excerpt(text: &str, needles: &[String], width: usize) -> String {
    // Heading marks carry no meaning out of their line
    let flat: String = text
        .split_whitespace()
        .filter(|word| !word.chars().all(|c| c == '#'))
        .collect::<Vec<_>>()
        .join(" ");
    let chars: Vec<char> = flat.chars().collect();
    let lower: Vec<char> = chars.iter().map(|c| fold(*c)).collect();
    let at = needles
        .iter()
        .filter_map(|needle| {
            let needle: Vec<char> = needle.chars().map(fold).collect();
            find(&lower, &needle)
        })
        .min()
        .unwrap_or(0);
    let start = at.saturating_sub(width / 3);
    let end = (start + width).min(chars.len());
    let start = end.saturating_sub(width).min(start);
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('…');
    }
    out
}

/// One char to one char, so positions in the folded text match the original
pub(crate) fn fold(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

pub(crate) fn find(hay: &[char], needle: &[char]) -> Option<usize> {
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&at| hay[at..at + needle.len()] == *needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpt_centers_on_the_first_needle() {
        let text = format!("{} the Target note {}", "a ".repeat(200), "b ".repeat(200));
        let out = excerpt(&text, &["target".to_string()], 40);
        assert!(out.starts_with('…') && out.ends_with('…'), "{out}");
        assert!(out.contains("Target"), "{out}");
        assert_eq!(excerpt("short   text\nhere", &[], 40), "short text here");
    }

    #[test]
    fn like_escape_keeps_wildcards_literal() {
        assert_eq!(like_escape("50%_a\\"), "50\\%\\_a\\\\");
        assert_eq!(terms("a-b \"c\"*"), ["a", "b", "c"]);
    }
}
