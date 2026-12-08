#[cfg(test)]
use std::cell::Cell;
use std::cmp::Reverse;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

#[cfg(test)]
use anyhow::bail;
use anyhow::{Context, Result};
use rusqlite::{Connection, params, params_from_iter};
use serde::{Deserialize, Serialize};

use crate::clock::{minute_utc, stamp_secs};
use crate::config::Config;
use crate::read::search::{Note, get_with};
use crate::store::acl::{Access, AclDeny};
use crate::store::db::Writer;
use crate::store::errors::{BadQuery, check_slug};
use crate::store::filters::source_prefix;
use crate::store::sqlite::{Db, WriterBusy, open_granted};
use crate::text::frontmatter::split_raw;
use crate::text::marks::{self, cut_note, last_turns, one_line, strip_marks};

pub const CONTEXT_LINE_CAP: usize = 200;

/// The characters of one profile note a session gets, past which the note is cut and points at `get`
const PROFILE_NOTE_CAP: usize = 900;

/// The characters of a handoff taken from a compaction summary that a session gets, the note keeps the rest
const SUMMARY_HANDOFF_CAP: usize = 2_500;

/// The characters the Recent sessions section takes at most, its heading and hint included
pub const RECENT_CAP: usize = 1_200;
const RECENT_SESSIONS: usize = 3;
/// Rows read past the ones shown, for sessions with nothing to show
const RECENT_ROWS: usize = 12;
/// The end of a session archive read for its last turns, the size the search evidence window reads
const TAIL_BYTES: u64 = 64 * 1024;
/// The most a session start reads of one archive that has no user turn in its last `TAIL_BYTES`
const WIDE_BYTES: u64 = 512 * 1024;
/// The characters of one message line, and the steps it shrinks by when the section runs out of room
const LINE_CAPS: [usize; 4] = [200, 150, 100, 60];
const TITLE_CAP: usize = 120;
const RECENT_HINT: &str =
    "For what an earlier session did, read these first, then `get <id>` for the whole session.";

#[cfg(test)]
thread_local! {
    /// Fails the Recent sessions query on this thread, for the test that the rest still prints
    static FAIL_RECENT: Cell<bool> = const { Cell::new(false) };
}

/// What `brain context` and `GET /api/context` return. `lines` counts the text past the cap, which
/// only always-rules reach
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionContext {
    pub project: String,
    pub text: String,
    pub lines: usize,
}

#[derive(Clone)]
struct DocRow {
    id: String,
    path: String,
    title: String,
    name: Option<String>,
    doc_type: String,
    scope: String,
}

/// `session` is the session that is starting, which Recent sessions leaves out
pub fn context_text(
    config: &Config,
    project: Option<&str>,
    source: Option<&str>,
    session: Option<&str>,
    access: &Access,
) -> Result<String> {
    let prefix = source_prefix(config, source)?;
    access.check_filters(None, project)?;
    if !access.has_read() {
        return Err(AclDeny.into());
    }
    let conns = open_granted(config, access)?;
    let grant = grant_clause(access, prefix.as_deref());
    let always = always_rows(&conns, project, &grant)?;
    let profile = profile_rows(&conns, &grant)?;
    let memory = match project {
        Some(project) => memory_rows(&conns, project, &grant)?,
        None => Vec::new(),
    };
    let handoff = match project {
        Some(project) => handoff_rows(&conns, project, &grant)?,
        None => Vec::new(),
    };

    let mut out = Vec::new();
    // Always-rules stay whole, past the line cap, because an agent must see every one
    append_whole(
        &mut out,
        section("Always", &note_blocks(config, &always, None)?),
    );
    append_capped(
        &mut out,
        section(
            "Profile",
            &note_blocks(config, &profile, Some(PROFILE_NOTE_CAP))?,
        ),
        CONTEXT_LINE_CAP,
    );
    append_capped(&mut out, memory_section(config, &memory)?, CONTEXT_LINE_CAP);
    // A session starts without this section rather than without its context
    let recent = match project {
        Some(project) => {
            recent_section(config, &conns, project, session, &grant).unwrap_or_else(|err| {
                eprintln!("context: recent sessions: {err:#}");
                Vec::new()
            })
        }
        None => Vec::new(),
    };
    // Recent sessions keeps its lines, so a long handoff never pushes it out
    let reserved = if recent.is_empty() {
        0
    } else {
        recent.len() + 1
    };
    append_capped(
        &mut out,
        section("Handoff", &handoff_blocks(config, &handoff)?),
        CONTEXT_LINE_CAP.saturating_sub(reserved),
    );
    append_capped(&mut out, recent, CONTEXT_LINE_CAP);
    Ok(out.join("\n"))
}

struct SessionRow {
    db: Db,
    doc: i64,
    id: String,
    path: String,
    title: String,
    agent: String,
    updated: Option<String>,
}

/// The project's newest agent sessions by their stamp, the one that is starting left out
fn session_rows(
    conns: &[(Db, Connection)],
    project: &str,
    session: Option<&str>,
    grant: &(String, Vec<String>),
) -> Result<Vec<SessionRow>> {
    #[cfg(test)]
    if FAIL_RECENT.get() {
        bail!("the test failed the recent sessions query");
    }

    let skip = if session.is_some() {
        " AND ifnull(d.name, '') != ?"
    } else {
        ""
    };
    let sql = format!(
        "SELECT d.id, d.path, d.title, ifnull(d.agent, ''), d.updated FROM docs d
         WHERE d.type = 'session' AND d.status IN ('active', 'stale') AND d.project = ?{skip}{}
         ORDER BY d.updated DESC LIMIT {RECENT_ROWS}",
        grant.0
    );
    let mut args = vec![project.to_string()];
    args.extend(session.map(str::to_string));
    args.extend(grant.1.clone());
    let mut rows = Vec::new();
    for (db, conn) in conns {
        let mut stmt = conn.prepare(&sql)?;
        let found = stmt.query_map(params_from_iter(&args), |row| {
            let doc = row.get::<_, i64>(0)?;
            Ok(SessionRow {
                db: *db,
                doc,
                id: format!("{}:{doc}", db.as_str()),
                path: row.get(1)?,
                title: row.get(2)?,
                agent: row.get(3)?,
                updated: row.get(4)?,
            })
        })?;
        for row in found {
            rows.push(row?);
        }
    }
    Ok(rows)
}

/// The first part of a compaction summary, the request, without the line before it and its label
fn summary_start(text: &str) -> &str {
    let mut text = text.trim();
    if text.starts_with("This session is being continued") {
        text = text
            .find("\nSummary:")
            .map(|at| &text[at + "\nSummary:".len()..])
            .or_else(|| text.split_once("\n\n").map(|(_, rest)| rest))
            .unwrap_or(text)
            .trim();
    }
    text = text.strip_prefix("Summary:").map_or(text, str::trim_start);
    // An opencode summary opens with a rule and a heading, which name no request
    while let Some((first, rest)) = text.split_once('\n') {
        let first = first.trim();
        if !first.is_empty() && first != "---" && !first.starts_with('#') {
            break;
        }

        text = rest.trim_start();
    }
    let first = text.lines().next().unwrap_or("");
    let numbered = first
        .split_once(". ")
        .is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    if let Some(colon) = first.find(':').filter(|colon| numbered && *colon < 60) {
        text = text[colon + 1..].trim_start();
    }
    text.split_once("\n\n").map_or(text, |(part, _)| part)
}

fn doc_file(config: &Config, path: &str) -> Option<PathBuf> {
    let (name, rel) = path.split_once('/')?;
    Some(config.source_named(name)?.path.join(rel))
}

/// One session of Recent sessions, which the session start prints and the project page renders
#[derive(Debug, Clone)]
pub(crate) struct Recent {
    pub id: String,
    /// `YYYY-MM-DD HH:MM` in UTC
    pub when: String,
    pub agent: String,
    pub title: String,
    summary: Option<(String, String)>,
    user: Option<String>,
    reply: Option<String>,
}

impl Recent {
    /// The labelled lines under the title, the summary first, each on one line of at most its cap
    pub(crate) fn turns(&self, summary_cap: usize, turn_cap: usize) -> Vec<(&str, String)> {
        let mut out = Vec::new();
        if let Some((label, text)) = &self.summary {
            out.push((label.as_str(), one_line(text, summary_cap)));
        }
        if let Some(user) = &self.user {
            out.push(("You", one_line(user, turn_cap)));
        }
        if let Some(reply) = &self.reply {
            out.push(("Last reply", one_line(reply, turn_cap)));
        }
        out
    }

    /// The turns at the widest cap the session start uses
    pub(crate) fn page_turns(&self) -> Vec<(&str, String)> {
        self.turns(LINE_CAPS[0], LINE_CAPS[0])
    }

    fn lines(&self, summary_cap: usize, turn_cap: usize) -> Vec<String> {
        let mut lines = vec![format!(
            "- {}, {}: {} ({})",
            self.when, self.agent, self.title, self.id
        )];
        for (label, text) in self.turns(summary_cap, turn_cap) {
            lines.push(format!("  {label}: {text}"));
        }
        lines
    }
}

/**
 * `head` and the most entries that fit `RECENT_CAP`, all at the widest caps that fit. The summary
 * lines shrink before the newer turns do, and an older session goes only when the narrowest caps
 * do not fit
 **/
fn fit(head: &[String], entries: &[Recent]) -> Vec<String> {
    for count in (1..=entries.len()).rev() {
        for turn_cap in LINE_CAPS {
            for summary_cap in LINE_CAPS {
                let mut lines = head.to_vec();
                for entry in &entries[..count] {
                    lines.extend(entry.lines(summary_cap, turn_cap));
                }
                if joined_len(&lines) <= RECENT_CAP {
                    return lines;
                }
            }
        }
    }
    Vec::new()
}

/// The characters of `lines` with a newline before each, as they join onto the section
fn joined_len(lines: &[String]) -> usize {
    lines.iter().map(|line| line.chars().count() + 1).sum()
}

/// What a read of a session must find to show it
#[derive(Clone, Copy)]
enum Need {
    /// A user turn or a summary
    Ask,
    /// Any of those or a reply, for a read that stopped short of the start of the file
    Reply,
}

fn recent_entry(row: &SessionRow, secs: u64, body: &str, need: Need) -> Option<Recent> {
    let turns = last_turns(body);
    let asked = turns.user.is_some() || turns.summary.is_some();
    if !asked && (matches!(need, Need::Ask) || turns.reply.is_none()) {
        return None;
    }

    let when = minute_utc(secs);
    let title = one_line(&row.title, TITLE_CAP);
    let title = if title.is_empty() {
        "untitled".to_string()
    } else {
        title
    };
    let agent = if row.agent.is_empty() {
        "agent".to_string()
    } else {
        row.agent.clone()
    };
    let summary = turns.summary.map(|(stamp, text)| {
        let label = match stamp.and_then(stamp_secs).map(minute_utc) {
            Some(at) if at.get(..10) == when.get(..10) => format!("Summary at {}", &at[11..]),
            Some(at) => format!("Summary at {at}"),
            None => "Summary".to_string(),
        };
        (label, summary_start(text).to_string())
    });
    Some(Recent {
        id: row.id.clone(),
        when,
        agent,
        title,
        summary,
        user: turns.user.map(str::to_string),
        reply: turns.reply.map(str::to_string),
    })
}

/**
 * Where a session's last `window` bytes start, moved back to the start of the chunk that holds
 * that point. A chunk never starts inside a code fence, so the headings read from there are the
 * file's own. 0, the whole file, for a short file or a doc with no chunk offsets yet
 **/
fn tail_start(conn: &Connection, doc: i64, file: &Path, window: u64) -> u64 {
    let Some(from) = fs::metadata(file)
        .ok()
        .and_then(|meta| meta.len().checked_sub(window))
        .and_then(|from| i64::try_from(from).ok())
    else {
        return 0;
    };
    conn.query_row(
        "SELECT byte_start FROM chunks WHERE doc_id = ?1 AND byte_start <= ?2
         ORDER BY ordinal DESC LIMIT 1",
        params![doc, from],
        |row| row.get::<_, i64>(0),
    )
    .ok()
    .and_then(|at| u64::try_from(at).ok())
    .unwrap_or(0)
}

fn entry_from(row: &SessionRow, secs: u64, file: &Path, from: u64, need: Need) -> Option<Recent> {
    let mut handle = File::open(file).ok()?;
    handle.seek(SeekFrom::Start(from)).ok()?;
    let mut bytes = Vec::new();
    handle.read_to_end(&mut bytes).ok()?;
    let raw = String::from_utf8_lossy(&bytes);
    let body = if from == 0 {
        split_raw(&raw).map_or(&*raw, |(_, body)| body)
    } else {
        &raw
    };
    // An append ends with the collector's update mark, which is no part of the last reply
    recent_entry(row, secs, &strip_marks(body).text, need)
}

/// The project's last `count` sessions with something to show, for the project page
pub(crate) fn recent_sessions(
    config: &Config,
    project: &str,
    access: &Access,
    count: usize,
) -> Result<Vec<Recent>> {
    let conns = open_granted(config, access)?;
    let grant = grant_clause(access, None);
    recent_entries(config, &conns, project, None, &grant, count)
}

fn recent_section(
    config: &Config,
    conns: &[(Db, Connection)],
    project: &str,
    session: Option<&str>,
    grant: &(String, Vec<String>),
) -> Result<Vec<String>> {
    let entries = recent_entries(config, conns, project, session, grant, RECENT_SESSIONS)?;
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let head = ["# Recent sessions".to_string(), RECENT_HINT.to_string()];
    Ok(fit(&head, &entries))
}

/// The last sessions of the project, newest first by `updated`, read again as seconds since a stamp may carry a zone
fn recent_entries(
    config: &Config,
    conns: &[(Db, Connection)],
    project: &str,
    session: Option<&str>,
    grant: &(String, Vec<String>),
    count: usize,
) -> Result<Vec<Recent>> {
    let mut dated: Vec<(u64, SessionRow, PathBuf)> = session_rows(conns, project, session, grant)?
        .into_iter()
        .filter_map(|row| {
            let file = doc_file(config, &row.path)?;
            let secs = row.updated.as_deref().and_then(stamp_secs)?;
            Some((secs, row, file))
        })
        .collect();
    dated.sort_by_key(|(secs, _, _)| Reverse(*secs));

    let mut entries = Vec::new();
    for (secs, row, file) in &dated {
        if entries.len() == count {
            break;
        }

        let conn = conns.iter().find(|(db, _)| *db == row.db).map(|(_, c)| c);
        let start = |window| conn.map_or(0, |conn| tail_start(conn, row.doc, file, window));
        // A tail with no user turn reads a wider one, which shows the reply alone when it has none
        // either, and a file the disk lost is skipped
        let from = start(TAIL_BYTES);
        let mut entry = entry_from(row, *secs, file, from, Need::Ask);
        if entry.is_none() && from > 0 {
            let wide = start(WIDE_BYTES);
            let need = if wide == 0 { Need::Ask } else { Need::Reply };
            entry = entry_from(row, *secs, file, wide, need);
        }
        entries.extend(entry);
    }
    Ok(entries)
}

fn grant_clause(access: &Access, prefix: Option<&str>) -> (String, Vec<String>) {
    let mut sql = String::new();
    let mut args = Vec::new();
    if let Some(prefix) = prefix {
        sql.push_str(" AND instr(d.path, ?) = 1");
        args.push(prefix.to_string());
    }
    let (grant, grant_args) = access.sql();
    sql.push_str(&grant);
    args.extend(grant_args);
    (sql, args)
}

fn always_rows(
    conns: &[(Db, Connection)],
    project: Option<&str>,
    grant: &(String, Vec<String>),
) -> Result<Vec<DocRow>> {
    let (scope_sql, mut args) = match project {
        Some(project) => {
            let mut args = vec![project.to_string()];
            args.extend(grant.1.clone());
            (
                "(d.scope = 'global' OR (d.scope = 'project' AND d.project = ?))".to_string(),
                args,
            )
        }
        None => ("d.scope = 'global'".to_string(), grant.1.clone()),
    };
    let sql = format!(
        "d.always = 1 AND d.status IN ('active', 'stale') AND {scope_sql}{}",
        grant.0
    );
    if project.is_none() {
        args.clone_from(&grant.1);
    }
    let mut rows = docs_where(conns, &sql, &args)?;
    rows.sort_by(|left, right| {
        let rank = |scope: &str| i32::from(scope != "global");
        rank(&left.scope)
            .cmp(&rank(&right.scope))
            .then_with(|| left.path.cmp(&right.path))
    });
    Ok(rows)
}

fn profile_rows(conns: &[(Db, Connection)], grant: &(String, Vec<String>)) -> Result<Vec<DocRow>> {
    let sql = format!(
        "d.always = 0 AND d.status IN ('active', 'stale') AND d.scope = 'global'
         AND (d.type = 'user' OR lower(ifnull(d.name, '')) = 'profile' OR d.path LIKE '%/profile.md'){}",
        grant.0
    );
    let mut rows = docs_where(conns, &sql, &grant.1)?;
    rows.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(rows)
}

fn memory_rows(
    conns: &[(Db, Connection)],
    project: &str,
    grant: &(String, Vec<String>),
) -> Result<Vec<DocRow>> {
    let sql = format!(
        "d.always = 0 AND d.status IN ('active', 'stale') AND d.project = ?
         AND instr(d.path, '/memory/') > 0{}",
        grant.0
    );
    let mut args = vec![project.to_string()];
    args.extend(grant.1.clone());
    let mut rows = docs_where(conns, &sql, &args)?;
    rows.retain(|row| !is_handoff(row));
    rows.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(rows)
}

fn handoff_rows(
    conns: &[(Db, Connection)],
    project: &str,
    grant: &(String, Vec<String>),
) -> Result<Vec<DocRow>> {
    let sql = format!(
        "d.always = 0 AND d.status IN ('active', 'stale') AND d.project = ?
         AND (d.type = 'handoff' OR d.path LIKE '%/handoff.md'){}",
        grant.0
    );
    let mut args = vec![project.to_string()];
    args.extend(grant.1.clone());
    let mut rows = docs_where(conns, &sql, &args)?;
    rows.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(rows)
}

/// The project's handoff note as `get` returns it, found through the grant filter the context uses
pub fn handoff(
    config: &Config,
    writer: &Writer,
    project: &str,
    access: &Access,
) -> Result<Option<Note>> {
    // The rule the handoff write uses, so a name answers the same on both. `check_project` allows a dot
    check_slug(project, "project")?;
    access.check_filters(None, Some(project))?;
    if !access.has_read() {
        return Err(AclDeny.into());
    }
    let conns = open_granted(config, access)?;
    let rows = handoff_rows(&conns, project, &grant_clause(access, None))?;
    match rows.first() {
        Some(row) => Ok(Some(get_with(config, writer, &row.id, access)?)),
        None => Ok(None),
    }
}

/// `handoff` for the CLI, which opens the writer or reads beside a server that holds it
pub fn handoff_here(config: &Config, project: &str) -> Result<Option<Note>> {
    let writer = match Writer::open(config) {
        Err(err) if err.downcast_ref::<WriterBusy>().is_some() => Writer::reader_only(),
        result => result?,
    };
    handoff(config, &writer, project, &Access::all())
}

/// What a read answers for a project that has no handoff note
pub fn no_handoff(project: &str) -> String {
    format!("no handoff for project {project}")
}

fn handoff_one(rows: &[DocRow]) -> Vec<DocRow> {
    rows.first().cloned().into_iter().collect()
}

/**
 * The project's handoff under its title. One taken from a compaction summary fits in
 * `SUMMARY_HANDOFF_CAP`, cut only in its summary, so its header and its last line, which points at
 * the newer turns, always show. An agent's handoff stays whole
 **/
fn handoff_blocks(config: &Config, rows: &[DocRow]) -> Result<Vec<String>> {
    let rows = handoff_one(rows);
    let Some(row) = rows.first() else {
        return Ok(Vec::new());
    };
    let body = note_body(config, &row.path)?;
    if !body.starts_with(marks::HEADING) {
        return note_blocks(config, &rows, None);
    }

    // The heading and the session line, then the summary, then the line that points at newer turns
    let Some(end) = body
        .find("\n\n")
        .and_then(|first| Some(first + 2 + body[first + 2..].find("\n\n")?))
    else {
        return note_blocks(config, &rows, Some(SUMMARY_HANDOFF_CAP));
    };
    let (head, rest) = body.split_at(end);
    let (summary, last) = match rest.trim().rsplit_once("\n\n") {
        Some((summary, last)) if last.starts_with(marks::NEWER) => (summary.trim_end(), Some(last)),
        _ => (rest.trim(), None),
    };
    let cut = format!(
        "This note is cut. Call `get {}` for the whole note.",
        row.id
    );
    let used = head.chars().count()
        + last.map_or(0, |last| last.chars().count() + 2)
        + cut.chars().count()
        + 4;
    let kept = cut_note(summary, SUMMARY_HANDOFF_CAP.saturating_sub(used));
    let mut lines = vec![format!("## {}", row.title)];
    lines.extend(head.lines().map(str::to_string));
    lines.push(String::new());
    lines.extend(kept.lines().map(str::to_string));
    if kept.len() < summary.len() {
        lines.push(String::new());
        lines.push(cut);
    }
    if let Some(last) = last {
        lines.push(String::new());
        lines.push(last.to_string());
    }
    Ok(lines)
}

fn docs_where(conns: &[(Db, Connection)], extra: &str, args: &[String]) -> Result<Vec<DocRow>> {
    let sql = format!(
        "SELECT d.id, d.path, d.title, d.name, d.type, d.scope
         FROM docs d WHERE {extra}"
    );
    let mut rows = Vec::new();
    for (db, conn) in conns {
        let mut stmt = conn.prepare(&sql)?;
        let found = stmt.query_map(rusqlite::params_from_iter(args), |row| {
            Ok(DocRow {
                id: format!("{}:{}", db.as_str(), row.get::<_, i64>(0)?),
                path: row.get(1)?,
                title: row.get(2)?,
                name: row.get(3)?,
                doc_type: row.get(4)?,
                scope: row.get(5)?,
            })
        })?;
        for row in found {
            rows.push(row?);
        }
    }
    rows.sort_by(|left, right| left.path.cmp(&right.path));
    rows.dedup_by(|left, right| left.path == right.path);
    Ok(rows)
}

fn is_memory_index(row: &DocRow) -> bool {
    let name = row.name.as_deref().unwrap_or("");
    if name.eq_ignore_ascii_case("memory") || name.eq_ignore_ascii_case("index") {
        return true;
    }
    let path = row.path.to_ascii_lowercase();
    path.ends_with("/memory.md") || path.ends_with("/memory/index.md")
}

fn is_handoff(row: &DocRow) -> bool {
    row.doc_type == "handoff" || row.path.to_ascii_lowercase().ends_with("/handoff.md")
}

/// Each note under its title. With `cap`, a body over that many characters is cut and followed by
/// the `get` call that returns the whole note
fn note_blocks(config: &Config, rows: &[DocRow], cap: Option<usize>) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    for row in rows {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push(format!("## {}", row.title));
        let body = note_body(config, &row.path)?;
        let kept = cap.map_or(body.as_str(), |cap| cut_note(&body, cap));
        lines.extend(kept.lines().map(str::to_string));
        if kept.len() < body.len() {
            lines.push(String::new());
            lines.push(format!(
                "This note is cut. Call `get {}` for the whole note.",
                row.id
            ));
        }
    }
    Ok(lines)
}

fn memory_section(config: &Config, rows: &[DocRow]) -> Result<Vec<String>> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let indexes: Vec<_> = rows.iter().filter(|row| is_memory_index(row)).collect();
    let body = if indexes.is_empty() {
        rows.iter()
            .map(|row| format!("- {}", row.title))
            .collect::<Vec<_>>()
    } else {
        let picked: Vec<_> = indexes.into_iter().cloned().collect();
        note_blocks(config, &picked, None)?
    };
    Ok(section("Memory", &body))
}

fn section(name: &str, body: &[String]) -> Vec<String> {
    if body.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!("# {name}")];
    lines.extend(body.iter().cloned());
    lines
}

pub(crate) fn note_body(config: &Config, path: &str) -> Result<String> {
    let (name, rel) = path.split_once('/').context("doc path has no source")?;
    let source = config
        .source(name)
        .with_context(|| format!("unknown source {name}"))?;
    let file = source.path.join(rel);
    let raw = fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
    Ok(crate::parse(&file, &raw).body.trim().to_string())
}

fn append_whole(out: &mut Vec<String>, lines: Vec<String>) {
    if lines.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push(String::new());
    }
    out.extend(lines);
}

fn append_capped(out: &mut Vec<String>, lines: Vec<String>, cap: usize) {
    if lines.is_empty() || out.len() >= cap {
        return;
    }
    let mut block = Vec::new();
    if !out.is_empty() {
        if out.len() + 1 >= cap {
            return;
        }
        block.push(String::new());
    }
    let room = cap - out.len() - block.len();
    block.extend(lines.into_iter().take(room));
    out.extend(block);
}

/// `brain context --project <repo>` with no server to talk to
pub fn load(config: &Config, project: &str, session: Option<&str>) -> Result<SessionContext> {
    let writer = match Writer::open(config) {
        // A server owns the writer, so the session starts with readers alone
        Err(err) if err.downcast_ref::<WriterBusy>().is_some() => Writer::reader_only(),
        result => result?,
    };
    load_with(config, &writer, project, session, &Access::all())
}

pub fn load_with(
    config: &Config,
    writer: &Writer,
    project: &str,
    session: Option<&str>,
    access: &Access,
) -> Result<SessionContext> {
    check_project(project)?;
    let text = context_text(config, Some(project), None, session, access)?;
    let lines = if text.is_empty() {
        0
    } else {
        text.lines().count()
    };
    let args = serde_json::json!({ "project": project });
    writer.log_query("context", &args.to_string(), i64::try_from(lines)?)?;
    Ok(SessionContext {
        project: project.to_string(),
        text,
        lines,
    })
}

/// What one session wrote to brain, read from the `source` of the notes it touched
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionActivity {
    /// The session wrote the project's handoff
    pub handoff: bool,
    /// The session wrote a note other than a handoff
    pub changed: bool,
}

pub fn session_activity(
    config: &Config,
    project: &str,
    session: &str,
    access: &Access,
) -> Result<SessionActivity> {
    check_project(project)?;
    access.check_filters(None, Some(project))?;
    if !access.has_read() {
        return Err(AclDeny.into());
    }
    let conns = open_granted(config, access)?;
    let grant = grant_clause(access, None);
    let mut out = SessionActivity {
        handoff: false,
        changed: false,
    };
    for (_, conn) in &conns {
        let sql = format!(
            "SELECT d.type = 'handoff' AND d.project = ? FROM docs d
             WHERE instr(d.source, ':session/') > 0
             AND substr(d.source, instr(d.source, ':session/') + 9) = ?
             AND ifnull(d.agent, '') != '{}'{}",
            marks::AGENT,
            grant.0
        );
        let mut args = vec![project.to_string(), session.to_string()];
        args.extend(grant.1.clone());
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(&args), |row| {
            row.get::<_, bool>(0)
        })?;
        for row in rows {
            if row? {
                out.handoff = true;
            } else {
                out.changed = true;
            }
        }
    }
    Ok(out)
}

pub(crate) fn check_project(project: &str) -> Result<()> {
    let mut chars = project.chars();
    let Some(first) = chars.next() else {
        return Err(BadQuery("project is missing".into()).into());
    };
    if !first.is_ascii_alphanumeric()
        || project.len() > 120
        || !chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(BadQuery(format!("project {project} is invalid")).into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::read::search::{get, search_reader};
    use crate::serve::ui::{self, Side};
    use crate::store::acl::{Access, Acl};
    use crate::store::filters::Filters;
    use crate::store::sqlite::open_reader;
    use crate::vault::session::{self, Session, Turn};
    use crate::vault::write::{self, Handoff};
    use crate::{config, serve::browse, upkeep::ingest};

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn config_at(dir: &Path) -> Config {
        let vault = dir.join("vault");
        let notes = dir.join("notes");
        let data = dir.join("data");
        fs::create_dir_all(&vault).unwrap();
        fs::create_dir_all(&notes).unwrap();
        fs::create_dir_all(&data).unwrap();
        config::parse(&format!(
            r#"
            vault = "{vault}"
            data_dir = "{data}"
            [[sources]]
            name = "vault"
            path = "{vault}"
            glob = "**/*.md"
            scope = "global"
            read_only = false
            [[sources]]
            name = "notes"
            path = "{notes}"
            glob = "**/*.md"
            scope = "personal"
            read_only = true
            "#,
            vault = vault.display(),
            notes = notes.display(),
            data = data.display(),
        ))
        .unwrap()
    }

    fn agent_access() -> Access {
        Acl::parse(
            r#"
            [client.agent]
            grants = [
              { scope = "global", perm = "read" },
              { scope = "project", project = "shop", perm = "write" },
            ]
            "#,
        )
        .unwrap()
        .access_for("agent")
    }

    #[test]
    fn context_orders_sections_and_keeps_each_projects_rules() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        let vault = dir.path().join("vault");
        write(
            &vault.join("global/always-rule.md"),
            "---\ntitle: Global rule\nscope: global\nalways: true\n---\n\nNever hard-wrap markdown.\n",
        );
        write(
            &vault.join("projects/shop/always-shop.md"),
            "---\ntitle: Shop rule\nscope: project\nproject: shop\nalways: true\n---\n\nShop deploys on Fridays.\n",
        );
        write(
            &vault.join("projects/tenor/always-tenor.md"),
            "---\ntitle: Tenor rule\nscope: project\nproject: tenor\nalways: true\n---\n\nTenor deploys never.\n",
        );
        write(
            &vault.join("global/profile.md"),
            "---\ntitle: Profile\nname: profile\ntype: user\nscope: global\n---\n\nAlice writes Rust.\n",
        );
        write(
            &vault.join("projects/shop/memory/MEMORY.md"),
            "---\ntitle: Memory\nname: MEMORY\nscope: project\nproject: shop\n---\n\nIndex of shop memory.\n",
        );
        write(
            &vault.join("projects/shop/handoff.md"),
            "---\ntitle: Handoff\nname: handoff\ntype: handoff\nscope: project\nproject: shop\n---\n\nLeave the server running.\n",
        );
        ingest::run(&config).unwrap();

        let text = context_text(&config, Some("shop"), None, None, &Access::all()).unwrap();
        let always = text.find("# Always").unwrap();
        let profile = text.find("# Profile").unwrap();
        let memory = text.find("# Memory").unwrap();
        let handoff = text.find("# Handoff").unwrap();
        assert!(
            always < profile && profile < memory && memory < handoff,
            "{text}"
        );
        assert!(text.contains("Never hard-wrap markdown."), "{text}");
        assert!(text.contains("Shop deploys on Fridays."), "{text}");
        assert!(!text.contains("Tenor deploys never."), "{text}");
        assert!(text.contains("Alice writes Rust."), "{text}");
        assert!(text.contains("Index of shop memory."), "{text}");
        assert!(text.contains("Leave the server running."), "{text}");

        let tenor = context_text(&config, Some("tenor"), None, None, &Access::all()).unwrap();
        assert!(tenor.contains("Tenor deploys never."), "{tenor}");
        assert!(!tenor.contains("Shop deploys on Fridays."), "{tenor}");
        assert!(tenor.contains("Never hard-wrap markdown."), "{tenor}");

        let hidden = context_text(&config, Some("tenor"), None, None, &agent_access()).unwrap();
        assert!(hidden.contains("Never hard-wrap markdown."), "{hidden}");
        assert!(!hidden.contains("Tenor deploys never."), "{hidden}");
        assert!(!hidden.contains("Shop deploys on Fridays."), "{hidden}");

        let notes =
            context_text(&config, Some("shop"), Some("notes"), None, &Access::all()).unwrap();
        assert!(!notes.contains("Never hard-wrap"), "{notes}");
    }

    #[test]
    fn a_handoff_is_read_by_project_under_the_callers_grants_and_keeps_its_rev() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        ingest::run(&config).unwrap();
        let writer = Writer::open(&config).unwrap();
        let leave = |project: &str, body: &str| {
            let req = Handoff {
                project: project.into(),
                body: body.into(),
                agent: "claude".into(),
                session: "s1".into(),
                idempotency_key: format!("key-{project}"),
            };
            write::handoff(&writer, &Access::all(), req).unwrap()
        };
        let written = leave("shop", "Leave the server running.");
        leave("tenor", "Tenor is paused.");

        for _ in 0..2 {
            let note = handoff(&config, &writer, "shop", &Access::all())
                .unwrap()
                .expect("shop has a handoff");
            assert_eq!((note.id.as_str(), note.rev), (written.id.as_str(), 1));
            assert!(note.body.contains("Leave the server running."), "{note:?}");
            assert!(note.body.contains("claude"), "{note:?}");
            assert_ne!(note.updated, None);
        }
        let none = handoff(&config, &writer, "nothing-here", &Access::all()).unwrap();
        assert!(none.is_none(), "{none:?}");
        // A name the write refuses is refused by the read too, where `context` takes it
        let dotted = handoff(&config, &writer, "shop.v2", &Access::all());
        assert!(
            dotted.is_err_and(|err| err.downcast_ref::<BadQuery>().is_some()),
            "a dotted project was read"
        );
        let req = Handoff {
            project: "shop.v2".into(),
            body: "Dotted.".into(),
            agent: "claude".into(),
            session: "s1".into(),
            idempotency_key: "key-dotted".into(),
        };
        let refused = write::handoff(&writer, &Access::all(), req);
        assert!(refused.is_err_and(|err| err.downcast_ref::<BadQuery>().is_some()));
        assert!(check_project("shop.v2").is_ok());

        let agent = agent_access();
        let own = handoff(&config, &writer, "shop", &agent).unwrap();
        assert!(own.is_some_and(|note| note.body.contains("Leave the server running.")));
        let other = handoff(&config, &writer, "tenor", &agent);
        assert!(!matches!(other, Ok(Some(_))), "{other:?}");
    }

    #[test]
    fn the_line_cap_cuts_later_sections_and_leaves_always_rules_whole() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        let vault = dir.path().join("vault");
        let handoff: String = (0..400)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let handoff = format!(
            "---\ntitle: Handoff\ntype: handoff\nscope: project\nproject: shop\n---\n\n{handoff}\n"
        );
        write(
            &vault.join("global/always-rule.md"),
            "---\ntitle: Global rule\nscope: global\nalways: true\n---\n\nNever hard-wrap markdown.\n",
        );
        write(&vault.join("projects/shop/handoff.md"), &handoff);
        ingest::run(&config).unwrap();
        let text = context_text(&config, Some("shop"), None, None, &Access::all()).unwrap();
        assert!(text.contains("line 150"), "{text}");
        assert!(text.contains("Never hard-wrap markdown."), "{text}");
        assert!(
            text.lines().count() <= CONTEXT_LINE_CAP,
            "{}",
            text.lines().count()
        );
        assert!(!text.contains("line 399"), "{text}");

        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        let vault = dir.path().join("vault");
        let rules: String = (0..250)
            .map(|n| format!("rule {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        write(
            &vault.join("global/always-rule.md"),
            &format!("---\ntitle: Global rule\nscope: global\nalways: true\n---\n\n{rules}\n"),
        );
        write(&vault.join("projects/shop/handoff.md"), &handoff);
        ingest::run(&config).unwrap();
        let text = context_text(&config, Some("shop"), None, None, &Access::all()).unwrap();
        assert!(text.contains("rule 249"), "{text}");
        assert!(
            text.lines().count() > CONTEXT_LINE_CAP,
            "{}",
            text.lines().count()
        );
        assert!(!text.contains("line 399"), "{text}");
    }

    const POINTER: &str = "This note is cut. Call `get ";

    fn user_note(vault: &Path, file: &str, title: &str, body: &str) {
        write(
            &vault.join("global").join(file),
            &format!("---\ntitle: {title}\ntype: user\nscope: global\n---\n\n{body}\n"),
        );
    }

    /// The id in the pointer line of the one cut note in `text`
    fn pointed_id(text: &str) -> &str {
        let line = text
            .lines()
            .find(|line| line.starts_with(POINTER))
            .unwrap_or_else(|| panic!("no pointer line in {text}"));
        line.strip_prefix(POINTER)
            .and_then(|rest| rest.strip_suffix("` for the whole note."))
            .unwrap_or_else(|| panic!("odd pointer line {line}"))
    }

    #[test]
    fn a_summary_starts_at_its_request_past_a_lead_in_a_rule_and_a_heading() {
        assert_eq!(
            summary_start(
                "This session is being continued from a previous conversation.\n\nSummary:\n1. Primary Request and Intent: ship the report.\n\n2. Next"
            ),
            "ship the report."
        );
        for opencode in [
            "---\n## Goal\n\nShip the weekly report.\n\n## Done\n\nNothing",
            "## Goal\nShip the weekly report.\n\n## Done",
        ] {
            assert_eq!(summary_start(opencode), "Ship the weekly report.");
        }
        assert_eq!(summary_start("## Goal"), "## Goal");
    }

    #[test]
    fn a_profile_note_under_the_cap_is_whole_and_has_no_pointer() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        let first = "Alice writes Rust. ".repeat(20);
        let last = "x".repeat(PROFILE_NOTE_CAP - first.trim().chars().count() - 2);
        let body = format!("{}\n\n{last}", first.trim());
        assert_eq!(body.chars().count(), PROFILE_NOTE_CAP);
        user_note(&dir.path().join("vault"), "profile.md", "Profile", &body);
        ingest::run(&config).unwrap();

        let text = context_text(&config, None, None, None, &Access::all()).unwrap();
        assert_eq!(text, format!("# Profile\n## Profile\n{body}"));
        assert!(!text.contains(POINTER), "{text}");
    }

    #[test]
    fn a_long_profile_note_is_cut_at_a_paragraph_and_points_at_get() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        let alpha = "Alpha fact stays. ".repeat(17);
        let beta = "Beta fact stays. ".repeat(18);
        let gamma = "Gamma fact goes. ".repeat(30);
        let body = format!(
            "{}\n\n{}\n\n{}\n\nThe zebrafish tail is far below.",
            alpha.trim(),
            beta.trim(),
            gamma.trim()
        );
        user_note(&dir.path().join("vault"), "log.md", "Log", &body);
        ingest::run(&config).unwrap();

        let text = context_text(&config, None, None, None, &Access::all()).unwrap();
        let id = pointed_id(&text);
        assert_eq!(
            text,
            format!(
                "# Profile\n## Log\n{}\n\n{}\n\n{POINTER}{id}` for the whole note.",
                alpha.trim(),
                beta.trim()
            )
        );
        assert!(!text.contains("Gamma"), "{text}");
        assert!(!text.contains("zebrafish"), "{text}");

        let note = get(&config, id).unwrap();
        assert!(note.body.contains(&body), "{}", note.body);
        let found = search_reader(&config, "zebrafish", &Filters::default()).unwrap();
        assert!(
            found.hits.iter().any(|hit| hit.id == id),
            "{:?}",
            found.hits
        );
        let file = fs::read_to_string(dir.path().join("vault/global/log.md")).unwrap();
        assert!(file.contains(&body), "{file}");
    }

    #[test]
    fn a_first_paragraph_over_the_cap_is_cut_at_a_sentence_or_line_end() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        let sentence = "A configuração da aplicação não é óbvia, então atenção à acentuação.";
        let body = format!("{sentence} ").repeat(30);
        user_note(&dir.path().join("vault"), "log.md", "Registro", &body);
        ingest::run(&config).unwrap();

        let text = context_text(&config, None, None, None, &Access::all()).unwrap();
        let id = pointed_id(&text);
        let kept = text
            .strip_prefix("# Profile\n## Registro\n")
            .and_then(|rest| rest.strip_suffix(&format!("\n\n{POINTER}{id}` for the whole note.")))
            .unwrap_or_else(|| panic!("{text}"));
        let whole = kept.chars().count().div_ceil(sentence.chars().count() + 1);
        assert_eq!(kept, format!("{sentence} ").repeat(whole).trim());
        assert!(kept.chars().count() <= PROFILE_NOTE_CAP, "{kept}");
        assert!(
            kept.len() > PROFILE_NOTE_CAP,
            "the cut counted bytes: {kept}"
        );

        let lines: Vec<_> = (0..200)
            .map(|n| format!("linha {n} da configuração sem ponto"))
            .collect();
        let body = lines.join("\n");
        let kept = cut_note(&body, PROFILE_NOTE_CAP);
        let count = kept.lines().count();
        assert_eq!(kept, lines[..count].join("\n"));
        assert!(kept.chars().count() <= PROFILE_NOTE_CAP, "{kept}");
        assert!(
            kept.chars().count() + lines[count].chars().count() + 1 > PROFILE_NOTE_CAP,
            "{kept}"
        );

        let unbroken = "ç".repeat(PROFILE_NOTE_CAP + 50);
        let kept = cut_note(&unbroken, PROFILE_NOTE_CAP);
        assert_eq!(kept.chars().count(), PROFILE_NOTE_CAP);
    }

    #[test]
    fn one_long_and_two_short_profile_notes_keep_their_headings_in_less_text() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        let vault = dir.path().join("vault");
        let editor = "Alice edits in Helix.";
        let shell = "Alice uses zsh.";
        let log: String = (0..40)
            .map(|n| format!("Status {n}: the work of week {n} went on as planned."))
            .collect::<Vec<_>>()
            .join("\n\n");
        user_note(&vault, "editor.md", "Editor", editor);
        user_note(&vault, "log.md", "Log", &log);
        user_note(&vault, "shell.md", "Shell", shell);
        ingest::run(&config).unwrap();

        let text = context_text(&config, None, None, None, &Access::all()).unwrap();
        let bodies = editor.len() + log.len() + shell.len();
        assert!(text.len() < bodies, "{} of {bodies}: {text}", text.len());
        let editor_at = text.find("## Editor").unwrap();
        let log_at = text.find("## Log").unwrap();
        let shell_at = text.find("## Shell").unwrap();
        assert!(editor_at < log_at && log_at < shell_at, "{text}");
        assert!(text.contains(editor) && text.contains(shell), "{text}");
        assert!(text.contains("Status 0:"), "{text}");
        assert!(!text.contains("Status 39:"), "{text}");
        assert_eq!(text.matches(POINTER).count(), 1, "{text}");
    }

    #[test]
    fn a_missing_index_is_an_error_and_never_empty_context() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        let err = context_text(&config, None, None, None, &Access::all()).unwrap_err();
        assert!(err.to_string().contains("missing index"), "{err:#}");
    }

    fn infra_and_webapp(dir: &Path) -> Config {
        let config = config_at(dir);
        let vault = dir.join("vault");
        write(
            &vault.join("global/never-rm.md"),
            "---\ntitle: never-rm\nname: never-rm\nscope: global\nalways: true\n---\n\nUse trash. Never rm.\n",
        );
        write(
            &vault.join("global/profile.md"),
            "---\ntitle: Profile\nname: profile\ntype: user\nscope: global\n---\n\nI live in Springfield.\n",
        );
        write(
            &vault.join("projects/infra/always-scripts.md"),
            "---\ntitle: infra-scripts\nscope: project\nproject: infra\nalways: true\n---\n\nScripts must be idempotent.\n",
        );
        write(
            &vault.join("projects/infra/memory/index.md"),
            "---\ntitle: Infra memory\nname: index\nscope: project\nproject: infra\n---\n\nServers, backups, certificates.\n",
        );
        write(
            &vault.join("projects/infra/handoff.md"),
            "---\ntitle: Handoff\nname: handoff\ntype: handoff\nscope: project\nproject: infra\n---\n\nThe certificate renewal is next.\n",
        );
        write(
            &vault.join("projects/webapp/always-emails.md"),
            "---\ntitle: never-log-emails\nscope: project\nproject: webapp\nalways: true\n---\n\nNever log user emails.\n",
        );
        write(
            &vault.join("projects/webapp/memory/index.md"),
            "---\ntitle: Webapp memory\nname: index\nscope: project\nproject: webapp\n---\n\nPages, forms, styles.\n",
        );
        ingest::run(&config).unwrap();
        config
    }

    #[test]
    fn load_returns_the_sections_in_order_under_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let config = infra_and_webapp(dir.path());
        let ctx = load(&config, "infra", None).unwrap();
        assert_eq!(ctx.project, "infra");
        let always = ctx.text.find("# Always").unwrap();
        let rule = ctx.text.find("Scripts must be idempotent.").unwrap();
        let profile = ctx.text.find("# Profile").unwrap();
        let memory = ctx.text.find("# Memory").unwrap();
        let handoff = ctx.text.find("# Handoff").unwrap();
        assert!(always < rule, "{}", ctx.text);
        assert!(rule < profile, "{}", ctx.text);
        assert!(profile < memory && memory < handoff, "{}", ctx.text);
        assert!(ctx.text.contains("Use trash. Never rm."), "{}", ctx.text);
        assert!(ctx.text.contains("I live in Springfield."), "{}", ctx.text);
        assert!(
            ctx.text.contains("Servers, backups, certificates."),
            "{}",
            ctx.text
        );
        assert!(
            ctx.text.contains("The certificate renewal is next."),
            "{}",
            ctx.text
        );
        assert_eq!(ctx.lines, ctx.text.lines().count());
        assert!(ctx.lines > 0 && ctx.lines <= CONTEXT_LINE_CAP, "{ctx:?}");
    }

    #[test]
    fn a_project_always_rule_stays_in_its_own_project() {
        let dir = tempfile::tempdir().unwrap();
        let config = infra_and_webapp(dir.path());
        let infra = load(&config, "infra", None).unwrap().text;
        assert!(infra.contains("Scripts must be idempotent."), "{infra}");
        assert!(!infra.contains("Never log user emails."), "{infra}");

        let webapp = load(&config, "webapp", None).unwrap().text;
        assert!(webapp.contains("Never log user emails."), "{webapp}");
        assert!(!webapp.contains("Scripts must be idempotent."), "{webapp}");
        assert!(webapp.contains("Use trash. Never rm."), "{webapp}");
        assert!(
            !webapp.contains("The certificate renewal is next."),
            "{webapp}"
        );
    }

    #[test]
    fn a_blank_or_odd_project_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let config = infra_and_webapp(dir.path());
        for project in ["", "../etc", "home lab"] {
            let err = load(&config, project, None).unwrap_err();
            assert!(err.downcast_ref::<BadQuery>().is_some(), "{project}");
        }
    }

    /// A session archive as the collector writes it, which a full ingest reads `updated` from
    fn session_doc(dir: &Path, project: &str, id: &str, updated: &str, turns: Vec<Turn>) {
        let session = Session {
            agent: "claude".into(),
            id: id.into(),
            title: Some(format!("Session {id}")),
            started: Some(updated.into()),
            updated: Some(updated.into()),
            turns,
            ..Session::default()
        };
        let path = dir.join(format!("data/raw/claude/2026-11/{id}.md"));
        write(&path, &session::render(&session, project));
    }

    fn talk(ask: &str, reply: &str) -> Vec<Turn> {
        vec![
            Turn::User(ask.into()),
            Turn::Thinking("hidden musing about the plan".into()),
            Turn::Tool {
                name: "Bash".into(),
                input: "{\"command\":\"rg toolcallword\"}".into(),
                output: "toolcallword found".into(),
                error: false,
            },
            Turn::Assistant(reply.into()),
            Turn::Tool {
                name: "Read".into(),
                input: "{\"file_path\":\"justfile\"}".into(),
                output: String::new(),
                error: false,
            },
        ]
    }

    /// The doc id of a session, as the section names it
    fn session_id(config: &Config, name: &str) -> String {
        let id: i64 = open_reader(&config.index_db())
            .unwrap()
            .query_row("SELECT id FROM docs WHERE name = ?1", [name], |row| {
                row.get(0)
            })
            .unwrap();
        format!("index:{id}")
    }

    fn recent(text: &str) -> &str {
        let at = text
            .find("# Recent sessions")
            .unwrap_or_else(|| panic!("no Recent sessions in {text}"));
        &text[at..]
    }

    #[test]
    fn recent_sessions_list_the_projects_newest_three_with_their_last_lines() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        write(
            &dir.path().join("vault/projects/shop/handoff.md"),
            "---\ntitle: Handoff\ntype: handoff\nscope: project\nproject: shop\n---\n\nLeave the server running.\n",
        );
        for (id, at) in [
            ("a1", "2026-11-18T10:00:00Z"),
            ("a2", "2026-11-18T11:00:00.250Z"),
            ("a3", "2026-11-18T12:00:00Z"),
            ("a4", "2026-11-18T13:49:30+00:00"),
        ] {
            session_doc(
                dir.path(),
                "shop",
                id,
                at,
                talk(&format!("ask {id}"), &format!("reply {id}")),
            );
        }
        session_doc(
            dir.path(),
            "tenor",
            "b1",
            "2026-11-18T15:00:00Z",
            talk("ask b1", "reply b1"),
        );
        ingest::run(&config).unwrap();

        let text = context_text(&config, Some("shop"), None, None, &Access::all()).unwrap();
        assert!(
            text.find("# Handoff") < text.find("# Recent sessions"),
            "{text}"
        );
        let want = format!(
            "# Recent sessions\n{RECENT_HINT}\n\
             - 2026-11-18 13:49, claude: Session a4 ({})\n  You: ask a4\n  Last reply: reply a4\n\
             - 2026-11-18 12:00, claude: Session a3 ({})\n  You: ask a3\n  Last reply: reply a3\n\
             - 2026-11-18 11:00, claude: Session a2 ({})\n  You: ask a2\n  Last reply: reply a2",
            session_id(&config, "a4"),
            session_id(&config, "a3"),
            session_id(&config, "a2"),
        );
        assert_eq!(recent(&text), want);
        for gone in ["a1", "b1", "hidden musing", "toolcallword", "justfile"] {
            assert!(!recent(&text).contains(gone), "{gone}: {text}");
        }

        // The session that is starting is left out, and the next older one takes its place
        let text = context_text(&config, Some("shop"), None, Some("a4"), &Access::all()).unwrap();
        assert!(!recent(&text).contains("ask a4"), "{text}");
        for shown in ["ask a3", "ask a2", "ask a1"] {
            assert!(recent(&text).contains(shown), "{shown}: {text}");
        }
    }

    #[test]
    fn a_long_session_is_read_from_its_tail_and_from_its_head_when_the_tail_has_no_ask() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        let filler = "the shed holds the kayak and the paddles. ".repeat(15);
        let mut turns = Vec::new();
        for n in 0..200 {
            turns.extend(talk(&format!("ask number {n}"), &filler));
        }
        // A heading inside a tool output near the end is not a turn
        turns.push(Turn::Tool {
            name: "Bash".into(),
            input: "cat notes.md".into(),
            output: "## user\n\nfenced fake ask\n\n## assistant\n\nfenced fake reply".into(),
            error: false,
        });
        turns.push(Turn::Assistant("the last real reply".into()));
        session_doc(dir.path(), "shop", "long", "2026-11-18T12:00:00Z", turns);

        let mut quiet = talk("the one ask", "first reply");
        for n in 0..250 {
            quiet.push(Turn::Tool {
                name: "Read".into(),
                input: format!("{{\"file_path\":\"src/{n}.rs\"}}"),
                output: filler.clone(),
                error: false,
            });
        }
        session_doc(dir.path(), "shop", "quiet", "2026-11-18T11:00:00Z", quiet);

        // The index holds no chunk of a summary, so one at the very end sits past every chunk start
        let mut ended = Vec::new();
        for n in 0..200 {
            ended.extend(talk(&format!("ended ask {n}"), &filler));
        }
        ended.push(Turn::Summary {
            at: Some("2026-11-18T10:00:00Z".into()),
            text: "Summary:\n1. Primary Request and Intent: the ended plan".into(),
        });
        session_doc(dir.path(), "shop", "ended", "2026-11-18T10:00:00Z", ended);
        ingest::run(&config).unwrap();
        for name in ["long", "quiet", "ended"] {
            let file = dir
                .path()
                .join(format!("data/raw/claude/2026-11/{name}.md"));
            assert!(
                fs::metadata(&file).unwrap().len() > 2 * TAIL_BYTES,
                "{name}"
            );
        }

        let text = context_text(&config, Some("shop"), None, None, &Access::all()).unwrap();
        let section = recent(&text);
        assert!(section.contains("  You: ask number 199\n"), "{section}");
        assert!(
            section.contains("  Last reply: the last real reply\n"),
            "{section}"
        );
        assert!(!section.contains("fenced fake"), "{section}");
        assert!(
            section.contains("  You: the one ask\n  Last reply: first reply\n"),
            "{section}"
        );
        let ended = format!(
            "- 2026-11-18 10:00, claude: Session ended ({})\n  Summary at 10:00: the ended plan",
            session_id(&config, "ended")
        );
        assert!(section.ends_with(&ended), "{section}");
    }

    #[test]
    fn a_session_with_no_ask_in_its_last_half_megabyte_shows_its_reply_alone() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        let output = "the build log line that repeats. ".repeat(20);
        let mut turns = talk("the only ask, far back", "starting");
        for n in 0..900 {
            turns.push(Turn::Tool {
                name: "Bash".into(),
                input: format!("{{\"command\":\"step {n}\"}}"),
                output: output.clone(),
                error: false,
            });
        }
        turns.push(Turn::Assistant("all 900 steps ran".into()));
        session_doc(dir.path(), "shop", "auto", "2026-11-18T12:00:00Z", turns);
        ingest::run(&config).unwrap();
        let file = dir.path().join("data/raw/claude/2026-11/auto.md");
        assert!(fs::metadata(&file).unwrap().len() > WIDE_BYTES + TAIL_BYTES);

        let text = context_text(&config, Some("shop"), None, None, &Access::all()).unwrap();
        let want = format!(
            "- 2026-11-18 12:00, claude: Session auto ({})\n  Last reply: all 900 steps ran",
            session_id(&config, "auto")
        );
        assert!(recent(&text).ends_with(&want), "{text}");
        assert!(!text.contains("the only ask"), "{text}");
    }

    #[test]
    fn long_messages_are_cut_with_the_marker_and_the_section_keeps_its_cap() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        let long =
            "The sync script needs bash four for its arrays and the host has three. ".repeat(20);
        let summary = format!(
            "This session is being continued from a previous conversation that ran out of context.\n\nSummary:\n1. Primary Request and Intent:\n   {long}"
        );
        for (id, at) in [
            ("l1", "2026-11-18T10:00:00Z"),
            ("l2", "2026-11-18T11:00:00Z"),
            ("l3", "2026-11-18T12:00:00Z"),
        ] {
            let mut turns = vec![Turn::Summary {
                at: Some(at.into()),
                text: summary.clone(),
            }];
            turns.extend(talk(&long, &long));
            session_doc(dir.path(), "shop", id, at, turns);
        }
        ingest::run(&config).unwrap();

        let text = context_text(&config, Some("shop"), None, None, &Access::all()).unwrap();
        let section = recent(&text);
        assert!(
            section.chars().count() <= RECENT_CAP,
            "{}: {section}",
            section.chars().count()
        );
        let you: Vec<_> = section
            .lines()
            .filter(|line| line.starts_with("  You: "))
            .collect();
        assert!(!you.is_empty(), "{section}");
        for line in section.lines().filter(|line| line.starts_with("  ")) {
            let (_, message) = line.split_once(": ").unwrap();
            assert!(message.ends_with('…'), "{line}");
            assert!(message.chars().count() <= LINE_CAPS[0], "{line}");
        }
        assert_eq!(section.matches("\n- ").count(), 3, "{section}");
        // The summaries shrink before the newer lines do
        let first: Vec<_> = section.lines().skip(2).take(4).collect();
        assert!(
            first[1].len() - "  Summary at 12:00: ".len() < first[2].len() - "  You: ".len(),
            "{section}"
        );
        assert!(
            first[1].starts_with("  Summary at 12:00: The sync script"),
            "{section}"
        );
        assert!(first[2].starts_with("  You: The sync script"), "{section}");
        assert!(
            first[3].starts_with("  Last reply: The sync script"),
            "{section}"
        );
    }

    #[test]
    fn a_compaction_summary_stands_for_the_turns_before_it_only() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        let summary = "This session is being continued from a previous conversation that ran out of context.\n\nSummary:\n1. Primary Request and Intent:\n   The owner wants just sync to run under bash.\n\n2. Key Technical Concepts:\n   - bash arrays and the quokkasummaryword";
        let mut only = talk("ask before the summary", "reply before the summary");
        only.push(Turn::Summary {
            at: Some("2026-11-18T14:20:00Z".into()),
            text: summary.into(),
        });
        session_doc(dir.path(), "shop", "s1", "2026-11-18T14:20:00Z", only);
        let mut newer = talk("ask before the summary", "reply before the summary");
        newer.push(Turn::Summary {
            at: Some("2026-11-17T23:50:00Z".into()),
            text: summary.into(),
        });
        newer.extend(talk(
            "now try it on the vps",
            "just sync now runs under bash",
        ));
        session_doc(dir.path(), "shop", "s2", "2026-11-18T09:00:00Z", newer);
        ingest::run(&config).unwrap();

        let text = context_text(&config, Some("shop"), None, None, &Access::all()).unwrap();
        let want = format!(
            "# Recent sessions\n{RECENT_HINT}\n\
             - 2026-11-18 14:20, claude: Session s1 ({})\n  Summary at 14:20: The owner wants just sync to run under bash.\n\
             - 2026-11-18 09:00, claude: Session s2 ({})\n  Summary at 2026-11-17 23:50: The owner wants just sync to run under bash.\n  You: now try it on the vps\n  Last reply: just sync now runs under bash",
            session_id(&config, "s1"),
            session_id(&config, "s2"),
        );
        assert_eq!(recent(&text), want);
        assert!(!text.contains("before the summary"), "{text}");

        // Search never reads a summary, while the turns around it are found as before
        let hidden = search_reader(&config, "quokkasummaryword", &Filters::default()).unwrap();
        assert!(hidden.hits.is_empty(), "{:?}", hidden.hits);
        let shown = search_reader(&config, "vps", &Filters::default()).unwrap();
        assert!(
            !shown.hits.is_empty(),
            "the turns after the summary are indexed"
        );
        let chunks: i64 = open_reader(&config.index_db())
            .unwrap()
            .query_row(
                "SELECT count(*) FROM chunks WHERE text LIKE '%quokkasummaryword%' OR text LIKE '%Primary Request%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(chunks, 0);
    }

    #[test]
    fn sessions_without_a_user_message_or_out_of_the_callers_grants_show_no_section() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        session_doc(
            dir.path(),
            "shop",
            "start-only",
            "2026-11-18T10:00:00Z",
            vec![Turn::Assistant("Ready.".into())],
        );
        session_doc(
            dir.path(),
            "tenor",
            "t1",
            "2026-11-18T10:00:00Z",
            talk("ask t1", "reply t1"),
        );
        ingest::run(&config).unwrap();

        let none = context_text(&config, Some("shop"), None, None, &Access::all()).unwrap();
        assert!(!none.contains("# Recent sessions"), "{none}");
        let empty = context_text(&config, Some("nothing"), None, None, &Access::all()).unwrap();
        assert!(!empty.contains("# Recent sessions"), "{empty}");

        let owner = context_text(&config, Some("tenor"), None, None, &Access::all()).unwrap();
        assert!(recent(&owner).contains("ask t1"), "{owner}");
        let agent = context_text(&config, Some("tenor"), None, None, &agent_access()).unwrap();
        assert!(!agent.contains("# Recent sessions"), "{agent}");
        assert!(!agent.contains("ask t1"), "{agent}");
    }

    /// Clears the injected failure when the test ends, also on a panic
    struct Healed;

    impl Drop for Healed {
        fn drop(&mut self) {
            FAIL_RECENT.set(false);
        }
    }

    #[test]
    fn a_failed_recent_sessions_query_leaves_the_other_sections_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let config = infra_and_webapp(dir.path());
        session_doc(
            dir.path(),
            "infra",
            "h1",
            "2026-11-18T10:00:00Z",
            talk("ask h1", "reply h1"),
        );
        ingest::run(&config).unwrap();
        let whole = load(&config, "infra", None).unwrap().text;
        assert!(recent(&whole).contains("ask h1"), "{whole}");

        let _healed = Healed;
        FAIL_RECENT.set(true);
        let ctx = load(&config, "infra", None).unwrap();
        assert!(!ctx.text.contains("# Recent sessions"), "{}", ctx.text);
        for kept in [
            "Use trash. Never rm.",
            "I live in Springfield.",
            "Servers, backups, certificates.",
            "The certificate renewal is next.",
        ] {
            assert!(ctx.text.contains(kept), "{kept}: {}", ctx.text);
        }
        assert_eq!(
            whole
                .find("# Recent sessions")
                .map(|at| &whole[..at])
                .map(str::trim_end),
            Some(ctx.text.as_str())
        );
    }

    fn project_page(config: &Config, name: &str) -> String {
        let project = browse::project(config, name, &Access::all()).unwrap();
        ui::project(&project, &Side::default()).0
    }

    #[test]
    fn the_project_page_lists_the_newest_five_sessions_with_links_and_escaped_text() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_at(dir.path());
        write(
            &dir.path().join("vault/projects/shop/handoff.md"),
            "---\ntitle: Handoff\ntype: handoff\nscope: project\nproject: shop\n---\n\nLeave the server running.\n",
        );
        write(
            &dir.path().join("vault/projects/quiet/handoff.md"),
            "---\ntitle: Quiet handoff\ntype: handoff\nscope: project\nproject: quiet\n---\n\nNothing ran here.\n",
        );
        for n in 1..=6 {
            let id = format!("p{n}");
            session_doc(
                dir.path(),
                "shop",
                &id,
                &format!("2026-11-18T1{n}:00:00Z"),
                talk(
                    &format!("ask {id} <b>bold</b>"),
                    &format!("reply {id} & more"),
                ),
            );
        }
        session_doc(
            dir.path(),
            "tenor",
            "t1",
            "2026-11-18T19:00:00Z",
            talk("ask t1", "reply t1"),
        );
        ingest::run(&config).unwrap();

        let html = project_page(&config, "shop");
        let at = |text: &str| html.find(text).unwrap_or_else(|| panic!("{text}: {html}"));
        let start = at("<h2>Recent sessions</h2>");
        assert!(at("<h2>Handoff</h2>") < start, "{html}");
        assert!(start < at("<h2>Memory and learnings</h2>"), "{html}");
        let section = &html[start..start + html[start..].find("</section>").unwrap()];
        assert_eq!(section.matches("<li>").count(), 5, "{section}");
        let mut last = 0;
        for n in (2..=6).rev() {
            let id = session_id(&config, &format!("p{n}"));
            let link = format!("<a href=\"/ui/docs/{id}\">Session p{n}</a>");
            let found = section
                .find(&link)
                .unwrap_or_else(|| panic!("{link}: {section}"));
            assert!(found > last, "p{n} out of order: {section}");
            last = found;
            assert!(
                section.contains(&format!(
                    "2026-11-18 1{n}:00</span><div><span class=\"kind\">claude</span>"
                )),
                "{section}"
            );
            for line in [
                format!("<span class=\"ctx\">You: ask p{n} &lt;b&gt;bold&lt;/b&gt;</span>"),
                format!("<span class=\"ctx\">Last reply: reply p{n} &amp; more</span>"),
            ] {
                assert!(section.contains(&line), "{line}: {section}");
            }
        }
        for gone in ["Session p1", "<b>bold", "Session t1", "toolcallword"] {
            assert!(!section.contains(gone), "{gone}: {section}");
        }

        let quiet = project_page(&config, "quiet");
        assert!(quiet.contains("Nothing ran here."), "{quiet}");
        assert!(!quiet.contains("Recent sessions"), "{quiet}");

        let _healed = Healed;
        FAIL_RECENT.set(true);
        let failed = project_page(&config, "shop");
        assert!(!failed.contains("Recent sessions"), "{failed}");
        assert!(failed.contains("Leave the server running."), "{failed}");
    }
}
