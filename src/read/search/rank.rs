#[cfg(test)]
use std::cell::Cell;
use std::cell::OnceCell;
use std::cmp::Ordering;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension};

use super::period::{iso_week, named_span};
use super::trace::{Boost, Trace};
use super::{COMMON, Candidate, Node, Pooled, RRF_K, RankFilter, db_path, meaning_words, parse_id};
use crate::config::{Config, SESSIONS};
use crate::ml::rerank::{TOP_N, WINDOW_TOKENS};
use crate::store::acl::Access;
use crate::store::db::Writer;
use crate::store::filters::{Filters, filter_sql};
use crate::store::sqlite::{Db, Reader};
use crate::store::vector::{Match, OVERFETCH};
use crate::text::operators::Parsed;
use crate::{clock, config, ml::rerank, store::vector, text::scan};

const PROJECT_BOOST: f64 = 0.25;

const RECENCY_BOOST: f64 = 0.25;

const RECENCY_HALF_LIFE_DAYS: f64 = 90.0;

/// A session's date says when the agent ran, not that it is the better answer, and one fusion rank
/// is worth under 2%, so a session's recency only breaks near ties
const SESSION_RECENCY_BOOST: f64 = 0.05;

/// Characters of a doc's title the reranker reads above the window, which says what the text is from
const RERANK_TITLE: usize = 80;

const PAGERANK_BOOST: f64 = 0.25;

const PAGERANK_DAMPING: f64 = 0.85;

const PAGERANK_ITERS: usize = 20;

const SUPERSEDED_WEIGHT: f64 = 0.4;

const ARCHIVE_WEIGHT: f64 = 0.4;

const MMR_SIM: f64 = 0.9;

/// Best score first. Equal scores order by path, then database and chunk, so no tie is left to the
/// order a map hands its rows out in
pub(super) fn final_order(a: &Pooled, b: &Pooled) -> Ordering {
    b.score
        .total_cmp(&a.score)
        .then_with(|| a.path.cmp(&b.path))
        .then_with(|| a.db.as_str().cmp(b.db.as_str()))
        .then_with(|| a.chunk_id.cmp(&b.chunk_id))
}

/// The factors of a row's boost, from `boosted_score` with one input at a time
pub(super) fn boost_parts(
    row: &Pooled,
    before: f64,
    linked: f64,
    boost_project: Option<&str>,
    now: SystemTime,
) -> Boost {
    let project = boosted_score(
        1.0,
        row.project.as_deref(),
        "",
        "",
        None,
        boost_project,
        now,
    );
    let status = boosted_score(1.0, None, &row.status, &row.path, None, None, now);
    let all = boosted_score(
        1.0,
        row.project.as_deref(),
        &row.status,
        &row.path,
        row.updated.as_deref(),
        boost_project,
        now,
    );
    let known = before * all * linked;
    Boost {
        before,
        project,
        recency: all / (project * status),
        status,
        pagerank: linked,
        period: if known > 0.0 { row.score / known } else { 1.0 },
        after: row.score,
    }
}

/// How many distinct words a note's name holds, counted without folding and with `COMMON` alone,
/// as the title list counted them before it folded accents. A name that holds "sobre" or an
/// accent would otherwise count fewer words and move up among names no query word of that kind
/// touches
fn name_size(name: &str) -> usize {
    name.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter_map(|token| {
            let lower = token.to_lowercase();
            if lower.chars().count() < 2 || COMMON.contains(&lower.as_str()) {
                return None;
            }
            Some(match lower.strip_suffix('s') {
                Some(stem) if stem.chars().count() > 2 => stem.to_string(),
                _ => lower,
            })
        })
        .collect::<HashSet<String>>()
        .len()
}

/**
 * The best `depth` matches in `table` that pass `filter`, by bm25. bm25 scores every match the
 * `ORDER BY rank` sees, so `newest` bounds it to that many of the newest matches, allowed or not.
 * FTS5 ranks alone, which keeps its own top-k shortcut, and one `json_each` query filters the
 * best `depth * OVERFETCH` ids. The join over every match runs only when too few of them pass.
 * The snippet is left for the final hits, `fill_snippets`
 **/
pub(super) fn rank_chunks(
    conn: &Connection,
    db: Db,
    table: &'static str,
    text: &str,
    filter: &RankFilter,
    depth: usize,
    newest: Option<usize>,
) -> Result<Vec<(f64, Candidate)>> {
    let floor: Option<i64> = match newest {
        Some(newest) => conn
            .query_row(
                &format!(
                    "SELECT rowid FROM {table} WHERE {table} MATCH ?1
                     ORDER BY rowid DESC LIMIT 1 OFFSET {}",
                    newest.saturating_sub(1)
                ),
                [text],
                |row| row.get(0),
            )
            .optional()?,
        None => None,
    };
    let floor = floor.unwrap_or(i64::MIN);
    if filter.narrow {
        let ranked = join_ranked(conn, table, text, floor, &filter.sql, depth)?;
        return load_ranked(conn, db, table, &ranked);
    }
    let wide = depth.saturating_mul(OVERFETCH);
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT rowid, rank FROM {table}
         WHERE {table} MATCH ?1 AND rowid >= ?2
         ORDER BY rank LIMIT {wide}"
    ))?;
    let found = stmt
        .query_map(rusqlite::params![text, floor], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let every = found.len() < wide;
    let mut ranked = allowed_ranked(conn, found, &filter.sql)?;
    if ranked.len() < depth && !every {
        ranked = join_ranked(conn, table, text, floor, &filter.sql, depth)?;
    }
    ranked.truncate(depth);
    load_ranked(conn, db, table, &ranked)
}

/// The ranked ids that pass the filter, in rank order
fn allowed_ranked(
    conn: &Connection,
    found: Vec<(i64, f64)>,
    filter: &(String, Vec<String>),
) -> Result<Vec<(i64, f64)>> {
    if found.is_empty() {
        return Ok(found);
    }
    #[cfg(test)]
    FILTERED.with(|n| n.set(n.get() + found.len()));
    let (clauses, args) = filter;
    let ids: Vec<i64> = found.iter().map(|(id, _)| *id).collect();
    let mut params = vec![serde_json::to_string(&ids)?];
    params.extend(args.iter().cloned());
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT c.id FROM json_each(?) j
         CROSS JOIN chunks c ON c.id = j.value
         CROSS JOIN docs d ON d.id = c.doc_id
         WHERE 1 = 1{clauses}"
    ))?;
    let kept = stmt
        .query_map(rusqlite::params_from_iter(params), |row| {
            row.get::<_, i64>(0)
        })?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(found
        .into_iter()
        .filter(|(id, _)| kept.contains(id))
        .collect())
}

/// Ranked ids the filter kept, from the join over every match, for when the best few fail it
fn join_ranked(
    conn: &Connection,
    table: &str,
    text: &str,
    floor: i64,
    filter: &(String, Vec<String>),
    depth: usize,
) -> Result<Vec<(i64, f64)>> {
    #[cfg(test)]
    JOINED.with(|n| n.set(n.get() + 1));
    let (clauses, args) = filter;
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {table}.rowid, {table}.rank
         FROM {table}
         CROSS JOIN chunks c ON c.id = {table}.rowid
         CROSS JOIN docs d ON d.id = c.doc_id
         WHERE {table} MATCH ?1 AND {table}.rowid >= ?2{clauses}
         ORDER BY {table}.rank LIMIT {depth}"
    ))?;
    let mut params: Vec<Value> = vec![text.to_string().into(), floor.into()];
    params.extend(args.iter().cloned().map(Into::into));
    Ok(stmt
        .query_map(rusqlite::params_from_iter(params), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The chunks of `ranked` in one query, in rank order
fn load_ranked(
    conn: &Connection,
    db: Db,
    table: &'static str,
    ranked: &[(i64, f64)],
) -> Result<Vec<(f64, Candidate)>> {
    if ranked.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<i64> = ranked.iter().map(|(id, _)| *id).collect();
    let mut stmt = conn.prepare_cached(
        "SELECT id, doc_id, heading, text FROM chunks
         WHERE id IN (SELECT value FROM json_each(?))",
    )?;
    let mut rows: HashMap<i64, (i64, Option<String>, String)> = HashMap::new();
    for row in stmt.query_map([serde_json::to_string(&ids)?], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            (row.get(1)?, row.get(2)?, row.get(3)?),
        ))
    })? {
        let (id, value) = row?;
        rows.insert(id, value);
    }
    Ok(ranked
        .iter()
        .filter_map(|(id, rank)| {
            let (doc_id, heading, text) = rows.remove(id)?;
            Some((
                *rank,
                Candidate {
                    db,
                    doc_id,
                    chunk_id: *id,
                    heading,
                    snippet: String::new(),
                    snippet_table: Some(table),
                    text,
                },
            ))
        })
        .collect())
}

/**
 * Sets the snippet of the rows that still lack one, one `snippet()` query per table, so the
 * function runs for the final hits and never for the candidates that fell out before them
 **/
pub(super) fn fill_snippets(
    rows: &mut [Pooled],
    conns: &HashMap<Db, Reader>,
    word: &str,
    tri: &str,
) -> Result<()> {
    let mut groups: HashMap<(Db, &'static str), Vec<i64>> = HashMap::new();
    for row in rows.iter() {
        if let Some(table) = row.snippet_table {
            groups
                .entry((row.db, table))
                .or_default()
                .push(row.chunk_id);
        }
    }
    let mut found: HashMap<(Db, i64), String> = HashMap::new();
    for ((db, table), ids) in groups {
        let Some(conn) = conns.get(&db) else {
            continue;
        };
        let text = if table == "chunks_tri" { tri } else { word };
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT rowid, snippet({table}, 0, '[', ']', '…', 16) FROM {table}
             WHERE {table} MATCH ?1 AND rowid IN (SELECT value FROM json_each(?2))"
        ))?;
        let rows = stmt.query_map(
            rusqlite::params![text, serde_json::to_string(&ids)?],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )?;
        for row in rows {
            let (id, snippet) = row?;
            #[cfg(test)]
            SNIPPETS.with(|n| n.set(n.get() + 1));
            found.insert((db, id), snippet);
        }
    }
    for row in rows.iter_mut() {
        if row.snippet_table.take().is_some() {
            row.snippet = found
                .remove(&(row.db, row.chunk_id))
                .unwrap_or_else(|| excerpt(&row.text));
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Ids the filter query of `rank_chunks` read on this thread, for the tests that bound it
    pub(super) static FILTERED: Cell<usize> = const { Cell::new(0) };
    /// Calls of the join over every match on this thread
    pub(super) static JOINED: Cell<usize> = const { Cell::new(0) };
    /// Rows `snippet()` produced on this thread
    pub(super) static SNIPPETS: Cell<usize> = const { Cell::new(0) };
}

/// Chunks of the docs that pass the operators, for a query with no word to match. The newest
/// docs come first, one chunk each unless a chunk check reads the text
#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "ranks and counts are far below 2^52, so they convert to f64 exactly"
)]
pub(super) fn scan_chunks(
    conn: &Connection,
    db: Db,
    filters: &Filters,
    access: &Access,
    ops: &Parsed,
    cap: usize,
) -> Result<Vec<(f64, Candidate)>> {
    let (clauses, args) = filter_sql(filters, access);
    let first = if ops.checks_chunks() {
        ""
    } else {
        " AND c.ordinal = (SELECT MIN(ordinal) FROM chunks WHERE doc_id = d.id)"
    };
    let sql = format!(
        "SELECT c.doc_id, c.id, c.heading, c.text
         FROM chunks c JOIN docs d ON d.id = c.doc_id
         WHERE 1 = 1{first}{clauses}
         ORDER BY d.updated DESC, d.path, c.ordinal LIMIT {cap}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args), |row| {
        let text: String = row.get(3)?;
        Ok(Candidate {
            db,
            doc_id: row.get(0)?,
            chunk_id: row.get(1)?,
            heading: row.get(2)?,
            snippet: excerpt(&text),
            snippet_table: None,
            text,
        })
    })?;
    let mut out = Vec::new();
    for (at, row) in rows.enumerate() {
        out.push((at as f64, row?));
    }
    Ok(out)
}

/**
 * Notes named for the query: the most of its uncommon words in the title or the file name first, and
 * among equals the name the words cover most. A note is ranked by its body everywhere else, so
 * `work/acme.md` lost "Acme work" to every daily briefing that mentions Acme. Sessions stay out,
 * since their title is the first prompt and names nothing
 **/
pub(super) fn titled(
    conn: &Connection,
    db: Db,
    query: &str,
    filter: &RankFilter,
    depth: usize,
) -> Result<Vec<(f64, Candidate)>> {
    let wanted: Vec<String> = meaning_words(query).into_iter().collect();
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let (clauses, filter_args) = &filter.sql;
    let sql = format!(
        "SELECT d.id, d.title, d.path, coalesce(d.updated, '') FROM docs d
         WHERE d.path NOT LIKE 'sessions/%' AND brain_named(d.title, d.path, ?){clauses}"
    );
    let mut args = vec![wanted.join(" ")];
    args.extend(filter_args.iter().cloned());
    let mut stmt = conn.prepare_cached(&sql)?;
    let docs = stmt
        .query_map(rusqlite::params_from_iter(args.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut scored: Vec<(f64, String, i64)> = docs
        .into_iter()
        .filter_map(|(doc_id, title, path, updated)| {
            let file = path.rsplit('/').next().unwrap_or(&path);
            let named = format!("{title} {}", file.trim_end_matches(".md"));
            let name = meaning_words(&named);
            let matched = wanted.iter().filter(|word| name.contains(*word)).count();
            // A name holding one word of a long question, such as the project's name, is not named for it
            (matched > 0 && matched * 2 >= wanted.len()).then(|| {
                #[expect(
                    clippy::as_conversions,
                    clippy::cast_precision_loss,
                    reason = "word counts of one title need no more than f64 precision"
                )]
                let cover = matched as f64 / name_size(&named).max(1) as f64;
                #[expect(
                    clippy::as_conversions,
                    clippy::cast_precision_loss,
                    reason = "word counts of one title need no more than f64 precision"
                )]
                let score = matched as f64 + cover / 2.0;
                (score, updated, doc_id)
            })
        })
        .collect();
    // Among names that match alike, the newest note wins, as the latest plan or journal should
    scored.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    scored.truncate(depth);
    first_chunks(
        conn,
        db,
        scored.into_iter().map(|(score, _, doc_id)| (score, doc_id)),
    )
}

/// Each doc's first chunk as a candidate with the doc's score, the form a doc-level list fuses in
fn first_chunks(
    conn: &Connection,
    db: Db,
    docs: impl Iterator<Item = (f64, i64)>,
) -> Result<Vec<(f64, Candidate)>> {
    let mut first = conn.prepare_cached(
        "SELECT id, heading, text FROM chunks WHERE doc_id = ?1 ORDER BY ordinal LIMIT 1",
    )?;
    let mut out = Vec::new();
    for (score, doc_id) in docs {
        let row = first
            .query_row([doc_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .optional()?;
        if let Some((chunk_id, heading, text)) = row {
            out.push((
                score,
                Candidate {
                    db,
                    doc_id,
                    chunk_id,
                    heading,
                    snippet: excerpt(&text),
                    snippet_table: None,
                    text,
                },
            ));
        }
    }
    Ok(out)
}

/**
 * Notes dated inside the period a query names, so "today journal" finds today's journal and not
 * every briefing that says "today". A note's date is the date in its file name, else its `created`.
 * The query's other words found in the path or title rank first, then the newest. Sessions stay
 * out, their date is when the agent ran and says nothing about what they are about
 **/
pub(super) fn dated(
    conn: &Connection,
    db: Db,
    span: &(i64, i64, String),
    filter: &RankFilter,
    depth: usize,
) -> Result<Vec<(f64, Candidate)>> {
    let (first, last, rest) = (span.0, span.1, &span.2);
    let mut keys: Vec<String> = (first..=last).map(clock::format_day).collect();
    let mut weeks: Vec<String> = (first..=last).filter_map(iso_week).collect();
    weeks.dedup();
    keys.extend(weeks);
    let (clauses, filter_args) = &filter.sql;
    let any = vec!["instr(d.path, ?) > 0"; keys.len()].join(" OR ");
    let sql = format!(
        "SELECT d.id, d.title, d.path, coalesce(d.created, '') FROM docs d
         WHERE d.path NOT LIKE 'sessions/%'
           AND ({any} OR substr(coalesce(d.created, ''), 1, 10) BETWEEN ? AND ?){clauses}"
    );
    let mut args = keys;
    args.push(clock::format_day(first));
    args.push(clock::format_day(last));
    args.extend(filter_args.iter().cloned());
    let wanted = meaning_words(rest);
    let mut stmt = conn.prepare_cached(&sql)?;
    let docs = stmt
        .query_map(rusqlite::params_from_iter(args.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut scored: Vec<(usize, i64, i64)> = docs
        .into_iter()
        .filter_map(|(doc_id, title, path, created)| {
            let file = path.rsplit('/').next().unwrap_or(&path);
            let span =
                named_span(file).or_else(|| clock::parse_day(&created).map(|day| (day, day)))?;
            (span.0 <= last && span.1 >= first).then(|| {
                let name = meaning_words(&format!("{title} {}", path.trim_end_matches(".md")));
                let matched = wanted.iter().filter(|word| name.contains(*word)).count();
                (matched, span.1.min(last), doc_id)
            })
        })
        .collect();
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    scored.truncate(depth);
    let count = scored.len();
    // The list's own order is the score, the fusion reads ranks
    first_chunks(
        conn,
        db,
        scored.into_iter().enumerate().map(|(rank, (_, _, doc_id))| {
            #[expect(
                clippy::as_conversions,
                clippy::cast_precision_loss,
                reason = "a rank within one list of at most the depth needs no more than f64 precision"
            )]
            let score = (count - rank) as f64;
            (score, doc_id)
        }),
    )
}

/// The docs of `rows` that are session archives
pub(super) fn session_docs(conn: &Connection, rows: &[(f64, Candidate)]) -> Result<HashSet<i64>> {
    let ids: Vec<i64> = rows.iter().map(|(_, cand)| cand.doc_id).collect();
    let mut stmt = conn.prepare_cached(
        "SELECT id FROM docs
         WHERE id IN (SELECT value FROM json_each(?1)) AND instr(path, ?2) = 1",
    )?;
    let found = stmt
        .query_map(
            rusqlite::params![serde_json::to_string(&ids)?, format!("{SESSIONS}/")],
            |row| row.get(0),
        )?
        .collect::<rusqlite::Result<HashSet<i64>>>()?;
    Ok(found)
}

pub(super) fn knn_candidates(
    conn: &Connection,
    db: Db,
    hits: &[Match],
) -> Result<Vec<(f64, Candidate)>> {
    let ids: Vec<i64> = hits.iter().map(|m| m.chunk_id).collect();
    let mut stmt = conn.prepare_cached(
        "SELECT id, doc_id, heading, text FROM chunks
         WHERE id IN (SELECT value FROM json_each(?))",
    )?;
    let mut rows: HashMap<i64, (i64, Option<String>, String)> = HashMap::new();
    for row in stmt.query_map([serde_json::to_string(&ids)?], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            (row.get(1)?, row.get(2)?, row.get(3)?),
        ))
    })? {
        let (id, value) = row?;
        rows.insert(id, value);
    }
    Ok(hits
        .iter()
        .filter_map(|m| {
            let (doc_id, heading, text) = rows.get(&m.chunk_id)?.clone();
            Some((
                f64::from(m.score),
                Candidate {
                    db,
                    doc_id,
                    chunk_id: m.chunk_id,
                    heading,
                    snippet: excerpt(&text),
                    snippet_table: None,
                    text,
                },
            ))
        })
        .collect())
}

pub(super) fn merge_lower_better(mut rows: Vec<(f64, Candidate)>) -> Vec<Candidate> {
    rows.sort_by(|a, b| {
        a.0.total_cmp(&b.0)
            .then_with(|| a.1.db.as_str().cmp(b.1.db.as_str()))
            .then_with(|| a.1.chunk_id.cmp(&b.1.chunk_id))
    });
    rows.into_iter().map(|(_, cand)| cand).collect()
}

pub(super) fn merge_higher_better(mut rows: Vec<(f64, Candidate)>) -> Vec<Candidate> {
    rows.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1.db.as_str().cmp(b.1.db.as_str()))
            .then_with(|| a.1.chunk_id.cmp(&b.1.chunk_id))
    });
    rows.into_iter().map(|(_, cand)| cand).collect()
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "ranks and counts are far below 2^52, so they convert to f64 exactly"
)]
/// Each list adds its weight over `RRF_K` plus the rank to every candidate it holds
pub(super) fn rrf(lists: &[(f64, Vec<Candidate>)]) -> HashMap<(Db, i64), f64> {
    let mut fused = HashMap::new();
    for (weight, list) in lists {
        for (rank, cand) in list.iter().enumerate() {
            *fused.entry((cand.db, cand.chunk_id)).or_default() +=
                weight / (RRF_K + rank as f64 + 1.0);
        }
    }
    fused
}

/**
 * One candidate per doc: its chunk with the highest summed ranks. A title or dated hit is the doc's
 * first chunk, a candidate of its own, so a doc keeps the better of its name and its body and never
 * their sum. Rejected: adding the title vote to the doc's best body chunk. On a set of 30 note
 * queries that let every daily note named `<date>-garden.md`, which passes the half rule on one
 * word and also matches in its body, pass `garden-setup.md` for "garden setup", and recall@10
 * went from 0.592 to 0.573 and MRR from 0.719 to 0.666. Equal chunks of a doc keep the lower id,
 * so the served chunk does not follow the order of a hash map
 **/
pub(super) fn fuse(lists: &[(f64, Vec<Candidate>)]) -> HashMap<Node, (f64, i64)> {
    let doc_of: HashMap<(Db, i64), i64> = lists
        .iter()
        .flat_map(|(_, list)| list)
        .map(|cand| ((cand.db, cand.chunk_id), cand.doc_id))
        .collect();
    let mut best: HashMap<Node, (f64, i64)> = HashMap::new();
    for ((db, chunk_id), score) in rrf(lists) {
        let Some(doc_id) = doc_of.get(&(db, chunk_id)) else {
            continue;
        };
        let slot = best.entry((db, *doc_id)).or_insert((score, chunk_id));
        if score
            .total_cmp(&slot.0)
            .then_with(|| slot.1.cmp(&chunk_id))
            .is_gt()
        {
            *slot = (score, chunk_id);
        }
    }
    best
}

/// The byte offset of the line of `text` that holds the most of `wanted`, the first of equals
pub(super) fn best_line(text: &str, wanted: &HashSet<String>) -> Option<usize> {
    let mut best: Option<(usize, usize)> = None;
    for (offset, line, _) in scan::lines_with_offsets(text) {
        let words = meaning_words(line);
        let n = wanted.iter().filter(|word| words.contains(*word)).count();
        if n > 0 && best.is_none_or(|(top, _)| n > top) {
            best = Some((n, offset));
        }
    }
    best.map(|(_, offset)| offset)
}

pub(super) fn rerank(
    writer: &Writer,
    query: &str,
    pooled: &mut [Pooled],
    budget: Duration,
    trace: &mut Trace,
) -> bool {
    if pooled.len() < 2 || budget.is_zero() {
        return false;
    }
    let n = pooled.len().min(TOP_N);
    // The window starts at the line with the most uncommon query words. The first place any word
    // matched was the top of the chunk for a question, where a stopword always matches
    let wanted = meaning_words(query);
    let windows: Vec<String> = pooled[..n]
        .iter()
        .map(|row| {
            let at = best_line(&row.text, &wanted).unwrap_or(0);
            let title: String = row.title.chars().take(RERANK_TITLE).collect();
            format!(
                "{title}\n{}",
                rerank::window_at(&row.text, at, WINDOW_TOKENS)
            )
        })
        .collect();
    match writer.rerank(query, &windows, budget) {
        Ok(Some(scores)) if scores.len() == n => {
            for (rank, (row, score)) in pooled[..n].iter_mut().zip(&scores).enumerate() {
                row.score = rerank::blend(rank + 1, f64::from(*score));
            }
            trace.reranked(&pooled[..n], &scores);
            // Blend and RRF live on different scales, so the tail sits under the lowest blended score
            shift_tail_below(pooled, n);
            true
        }
        Ok(_) => false,
        Err(err) => {
            eprintln!("rerank: {err:#}");
            false
        }
    }
}

pub(super) fn shift_tail_below(pooled: &mut [Pooled], n: usize) {
    if n >= pooled.len() {
        return;
    }
    let Some(floor) = pooled[..n]
        .iter()
        .map(|row| row.score)
        .min_by(f64::total_cmp)
    else {
        return;
    };
    let Some(tail_max) = pooled[n..]
        .iter()
        .map(|row| row.score)
        .max_by(f64::total_cmp)
    else {
        return;
    };
    if tail_max < floor {
        return;
    }
    let shift = tail_max - floor + 1e-6;
    for row in &mut pooled[n..] {
        row.score -= shift;
    }
}

/// path, title, type, scope, project, status, updated and a session's parent of a doc
type PooledDoc = (
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
);

/// The docs of `items` in one query, each with the score of its best chunk
pub(super) fn load_pooled(conn: &Connection, items: &[(&Candidate, f64)]) -> Result<Vec<Pooled>> {
    let ids: Vec<i64> = items.iter().map(|(cand, _)| cand.doc_id).collect();
    let mut stmt = conn.prepare_cached(
        "SELECT id, path, title, type, scope, project, status, updated,
                CASE WHEN type = 'session' AND json_type(props, '$.parent') = 'text'
                     THEN json_extract(props, '$.parent') END
         FROM docs WHERE id IN (SELECT value FROM json_each(?))",
    )?;
    let mut docs: HashMap<i64, PooledDoc> = HashMap::new();
    for row in stmt.query_map([serde_json::to_string(&ids)?], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            (
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
            ),
        ))
    })? {
        let (id, doc) = row?;
        docs.insert(id, doc);
    }
    Ok(items
        .iter()
        .filter_map(|(cand, score)| {
            let (path, title, doc_type, scope, project, status, updated, parent) =
                docs.get(&cand.doc_id)?.clone();
            Some(Pooled {
                db: cand.db,
                doc_id: cand.doc_id,
                chunk_id: cand.chunk_id,
                score: *score,
                path,
                title,
                doc_type,
                scope,
                project,
                status,
                heading: cand.heading.clone(),
                snippet: cand.snippet.clone(),
                snippet_table: cand.snippet_table,
                text: cand.text.clone(),
                updated,
                parent,
                reruns: 0,
            })
        })
        .collect())
}

pub(super) fn boosted_score(
    score: f64,
    project: Option<&str>,
    status: &str,
    path: &str,
    updated: Option<&str>,
    boost_project: Option<&str>,
    now: SystemTime,
) -> f64 {
    let mut score = score;
    if boost_project.is_some() && project == boost_project {
        score *= 1.0 + PROJECT_BOOST;
    }
    if let Some(updated) = updated
        && let Some(age) = age_days(updated, now)
    {
        let boost = if config::is_session_archive(path) {
            SESSION_RECENCY_BOOST
        } else {
            RECENCY_BOOST
        };
        score *= 1.0 + boost * 0.5_f64.powf(age.max(0.0) / RECENCY_HALF_LIFE_DAYS);
    }
    if status == "superseded" {
        score *= SUPERSEDED_WEIGHT;
    }
    if path.split('/').any(|seg| seg == "archive") {
        score *= ARCHIVE_WEIGHT;
    }
    score
}

pub(super) fn pagerank_multiplier(pr: f64, max_pr: f64) -> f64 {
    if max_pr <= 0.0 {
        1.0
    } else {
        1.0 + PAGERANK_BOOST * (pr / max_pr)
    }
}

pub(crate) fn link_edges(conns: &HashMap<Db, Reader>) -> Result<Vec<(Node, Node)>> {
    let mut edges = Vec::new();
    for (&src_db, conn) in conns {
        let mut stmt = conn.prepare("SELECT src, dst FROM links")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (src, dst) = row?;
            let Ok((dst_db, dst_id)) = parse_id(&dst) else {
                continue;
            };
            edges.push(((src_db, src), (dst_db, dst_id)));
        }
    }
    Ok(edges)
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "ranks and counts are far below 2^52, so they convert to f64 exactly"
)]
pub(crate) fn pagerank(edges: &[(Node, Node)]) -> HashMap<Node, f64> {
    let mut index: HashMap<Node, usize> = HashMap::new();
    let mut nodes = Vec::new();
    let mut seen = HashSet::new();
    let mut unique = Vec::new();
    for &edge in edges {
        if edge.0 == edge.1 || !seen.insert(edge) {
            continue;
        }
        unique.push(edge);
        for node in [edge.0, edge.1] {
            if let Entry::Vacant(slot) = index.entry(node) {
                slot.insert(nodes.len());
                nodes.push(node);
            }
        }
    }
    let n = nodes.len();
    if n == 0 {
        return HashMap::new();
    }

    let mut outbound = vec![Vec::new(); n];
    for &(src, dst) in &unique {
        outbound[index[&src]].push(index[&dst]);
    }

    let n_f = n as f64;
    let mut rank = vec![1.0 / n_f; n];
    let teleport = (1.0 - PAGERANK_DAMPING) / n_f;
    for _ in 0..PAGERANK_ITERS {
        let mut next = vec![teleport; n];
        let mut dangling = 0.0;
        for (i, outs) in outbound.iter().enumerate() {
            if outs.is_empty() {
                dangling += rank[i];
                continue;
            }
            let share = PAGERANK_DAMPING * rank[i] / outs.len() as f64;
            for &j in outs {
                next[j] += share;
            }
        }
        let extra = PAGERANK_DAMPING * dangling / n_f;
        for value in &mut next {
            *value += extra;
        }
        rank = next;
    }
    nodes.into_iter().zip(rank).collect()
}

fn age_days(iso: &str, now: SystemTime) -> Option<f64> {
    let y: i32 = iso.get(0..4)?.parse().ok()?;
    let m: u32 = iso.get(5..7)?.parse().ok()?;
    let d: u32 = iso.get(8..10)?.parse().ok()?;
    if iso.as_bytes().get(4) != Some(&b'-') || iso.as_bytes().get(7) != Some(&b'-') {
        return None;
    }
    let then = days_from_civil(y, m, d)?;
    let unix = now.duration_since(UNIX_EPOCH).ok()?.as_secs() / 86400;
    Some(f64::from(u32::try_from(unix).ok()?) - f64::from(then))
}

fn days_from_civil(y: i32, m: u32, d: u32) -> Option<i32> {
    // Unix epoch day number, Howard Hinnant civil_from_days inverse
    if !(1..=12).contains(&m) || d == 0 || d > 31 {
        return None;
    }
    let y = y - i32::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400).unsigned_abs();
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + i32::try_from(doe).ok()? - 719_468)
}

pub(super) fn chunk_vectors_for(config: &Config, rows: &[Pooled]) -> HashMap<(Db, i64), Vec<i8>> {
    let mut ids: HashMap<Db, Vec<i64>> = HashMap::new();
    for row in rows {
        ids.entry(row.db).or_default().push(row.chunk_id);
    }
    let mut out = HashMap::new();
    for (db, ids) in ids {
        let Ok(found) = vector::chunk_vectors(&db_path(config, db), &ids) else {
            continue;
        };
        for (id, vector) in found {
            out.insert((db, id), vector);
        }
    }
    out
}

pub(super) fn drop_near_duplicates(
    rows: Vec<Pooled>,
    vectors: &HashMap<(Db, i64), Vec<i8>>,
    limit: usize,
    trace: &mut Trace,
) -> Vec<Pooled> {
    // Vectors usually decide, so a row's token set is built only when a comparison needs it
    let tokens: Vec<OnceCell<HashSet<String>>> = rows.iter().map(|_| OnceCell::new()).collect();
    let mut kept: Vec<usize> = Vec::new();
    let mut reruns = vec![0; rows.len()];
    for at in 0..rows.len() {
        // trim_budget and truncate only shrink this list further
        if kept.len() >= limit {
            break;
        }
        if let Some(&other) = kept.iter().find(|&&other| {
            too_similar(
                &rows[at],
                &rows[other],
                vectors,
                &tokens[at],
                &tokens[other],
            )
        }) {
            trace.dropped(&rows[at], "near-duplicate", Some(&rows[other]));
            if is_rerun(&rows[at], &rows[other]) {
                reruns[other] += 1;
            }
            continue;
        }
        kept.push(at);
    }
    let mut slots: Vec<Option<Pooled>> = rows.into_iter().map(Some).collect();
    kept.into_iter()
        .filter_map(|at| {
            let mut row = slots[at].take()?;
            row.reruns = reruns[at];
            Some(row)
        })
        .collect()
}

/// Another run of the same task: a session with the exact title of the session it duplicates
fn is_rerun(dropped: &Pooled, kept: &Pooled) -> bool {
    dropped.title == kept.title
        && config::is_session_archive(&dropped.path)
        && config::is_session_archive(&kept.path)
}

fn too_similar(
    a: &Pooled,
    b: &Pooled,
    vectors: &HashMap<(Db, i64), Vec<i8>>,
    a_tokens: &OnceCell<HashSet<String>>,
    b_tokens: &OnceCell<HashSet<String>>,
) -> bool {
    if let (Some(left), Some(right)) = (
        vectors.get(&(a.db, a.chunk_id)),
        vectors.get(&(b.db, b.chunk_id)),
    ) {
        return f64::from(vector::cosine(left, right)) >= MMR_SIM;
    }
    token_jaccard(
        a_tokens.get_or_init(|| token_set(&a.text)),
        b_tokens.get_or_init(|| token_set(&b.text)),
    ) >= MMR_SIM
}

fn token_set(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .collect()
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "counts are far below 2^52, so they convert to f64 exactly"
)]
fn token_jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let inter = a.intersection(b).count();
    let union = a.union(b).count();
    if union == 0 {
        0.0
    } else {
        inter as f64 / union as f64
    }
}

pub(super) fn excerpt(text: &str) -> String {
    const MAX: usize = 180;
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = flat.chars().count();
    if count <= MAX {
        return flat;
    }
    let end = flat.char_indices().nth(MAX).map_or(flat.len(), |(i, _)| i);
    format!("{}…", &flat[..end])
}

#[cfg(test)]
mod tests {

    use std::time::SystemTime;

    use super::{
        PAGERANK_BOOST, RECENCY_BOOST, SESSION_RECENCY_BOOST, best_line, boosted_score, pagerank,
        pagerank_multiplier,
    };
    use crate::ml::rerank::WINDOW_TOKENS;
    use crate::read::search::meaning_words;
    use crate::store::sqlite::Db;
    use crate::{clock, ml::rerank};

    #[test]
    fn the_rerank_window_starts_at_the_line_with_the_uncommon_words() {
        let filler = "the first lines are about the weather and the plans for the day\n".repeat(60);
        let text = format!("{filler}the zebrafinch nests in the garden shed\n{filler}");
        let wanted = meaning_words("where do the zebrafinch nest");
        let at = best_line(&text, &wanted).unwrap();
        assert!(text[at..].starts_with("the zebrafinch nests"), "{at}");
        let window = rerank::window_at(&text, at, WINDOW_TOKENS);
        assert!(window.contains("zebrafinch"), "{window}");
        // The first place any query word matched is the top of the text, where "the" is
        assert!(
            !rerank::match_window(&text, "where do the zebrafinch nest", WINDOW_TOKENS)
                .contains("zebrafinch")
        );
        assert_eq!(best_line("nothing here", &wanted), None);
    }

    #[test]
    fn a_fresh_session_gets_less_recency_than_a_fresh_note() {
        let now = SystemTime::now();
        let today = clock::format_day(clock::today());
        let score = |path: &str| boosted_score(1.0, None, "active", path, Some(&today), None, now);
        let session = score("sessions/claude/2026-11/s.md");
        let note = score("vault/global/n.md");
        assert!(
            (session - (1.0 + SESSION_RECENCY_BOOST)).abs() < 1e-9,
            "{session}"
        );
        assert!((note - (1.0 + RECENCY_BOOST)).abs() < 1e-9, "{note}");
    }

    #[test]
    fn pagerank_puts_a_hub_above_its_sources() {
        let src_a = (Db::Index, 1);
        let src_b = (Db::Personal, 2);
        let hub = (Db::Index, 3);
        let ranks = pagerank(&[(src_a, hub), (src_b, hub)]);
        assert!(ranks[&hub] > ranks[&src_a], "{ranks:?}");
        assert!(ranks[&hub] > ranks[&src_b], "{ranks:?}");
        let mass: f64 = ranks.values().sum();
        assert!((mass - 1.0).abs() < 1e-9, "{mass}");
    }

    #[test]
    fn pagerank_ignores_self_loops_and_duplicate_edges() {
        let src = (Db::Index, 1);
        let hub = (Db::Index, 2);
        let once = pagerank(&[(src, hub)]);
        let noisy = pagerank(&[(src, hub), (src, hub), (hub, hub)]);
        assert_eq!(once[&hub], noisy[&hub]);
        assert!(pagerank(&[]).is_empty());
        assert!(pagerank(&[(hub, hub)]).is_empty());
    }

    #[test]
    fn pagerank_multiplier_is_identity_without_a_graph() {
        assert_eq!(pagerank_multiplier(0.0, 0.0), 1.0);
        assert_eq!(pagerank_multiplier(0.4, 0.4), 1.0 + PAGERANK_BOOST);
        assert_eq!(pagerank_multiplier(0.0, 0.4), 1.0);
    }
}
