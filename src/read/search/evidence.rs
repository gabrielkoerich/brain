#[cfg(test)]
use std::cell::Cell;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::Builder;
use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension};

use super::rank::best_line;
use super::trace::{Laps, Trace, TurnScores};
use super::{
    Around, ChunkTurn, EVIDENCE_ENDS, Evidence, Hit, PickAsk, Picked, PlacedTurn, Pooled,
    RELATED_LIMIT, ReadSession, Ref, SECOND_TURN_HITS, Serving, SessionChunk, SessionTurn,
    TOKEN_BUDGET, TURN_TOKENS, doc_ref_id, identifier_words, meaning_words, phrase_form,
    session_file, spent, url_for,
};
use crate::config::Config;
use crate::store::acl::Access;
use crate::store::filters::{Filters, filter_sql};
use crate::store::sqlite::{Db, Reader};
use crate::text::marks::{strip_marks, summary_time};
use crate::text::scan::Heading;
use crate::{
    config,
    ml::embed,
    store::vector,
    text::{chunk, scan},
};

/// Tokens of its snippet a hit keeps once the hits before it have used the token budget
pub(super) const BRIEF_TOKENS: usize = 40;

/// Bytes read on each side of a session chunk to find the turns around it
const TURN_WINDOW: u64 = 32 * 1024;

/// Clip on the assistant's turn a later hit shows after a best turn that is the user's question
pub(super) const ANSWER_TOKENS: usize = 100;

/// Clip on the tool line a best turn shows for an identifier its prose does not hold
pub(super) const TOOL_LINE_TOKENS: usize = 40;

/// The chunks of its session a hit reads, the nearest to the one that ranked. At 900 tokens a
/// chunk it is about the 64 KiB the neighbouring turns already read from the archive
pub(super) const SESSION_READ_CHUNKS: usize = 16;

/// A second turn holds at least this share of the best turn's weight. Under half, it holds the
/// query's common words and not the rare ones that made the best turn
const SECOND_TURN_SHARE: f64 = 0.5;

/// The candidate turns of the pick whose text is cut and counted, the best by word score
const PICK_TURNS: usize = 200;

/// The vector's share of a candidate turn's score in the pick, the word score holds the rest
const VECTOR_WEIGHT: f64 = 0.5;

/// Of the one turn a later hit read past its best turn, keeps the assistant's answer, clipped
pub(super) fn answer_only(evidence: &mut Evidence) {
    evidence.before = None;
    evidence.after = evidence
        .after
        .take()
        .filter(|turn| turn.role == "assistant")
        .map(|turn| SessionTurn {
            text: chunk::take_tokens(&turn.text, ANSWER_TOKENS),
            ..turn
        });
}

/// The tokens a hit costs the budget, by part
struct HitCost {
    /// Its names and snippet
    shown: usize,
    /// Its further turns
    also: usize,
    /// The answer after its best turn
    answer: usize,
}

/// The tokens of a hit that count toward the budget
pub(super) fn hit_tokens(hit: &Hit) -> usize {
    name_tokens(hit) + chunk::count_tokens(&hit.snippet)
}

/// The tokens of what names a hit, its title and the heading it shows
fn name_tokens(hit: &Hit) -> usize {
    chunk::count_tokens(&hit.title) + hit.shown_heading().map_or(0, chunk::count_tokens)
}

/// The tokens of the answer a hit past the first `detailed` shows after its best turn. The turns
/// around the first hits sit outside the budget
fn answer_tokens(hit: &Hit, at: usize, detailed: usize) -> usize {
    if at < detailed {
        return 0;
    }

    hit.evidence
        .as_ref()
        .and_then(|evidence| evidence.after.as_ref())
        .map_or(0, |turn| chunk::count_tokens(&turn.text))
}

/// The tokens of the further turns a hit serves, which count toward the budget
pub(super) fn also_tokens(hit: &Hit) -> usize {
    hit.evidence.as_ref().map_or(0, |evidence| {
        evidence
            .also
            .iter()
            .chain(&evidence.also_list)
            .map(|turn| chunk::count_tokens(&turn.text))
            .sum()
    })
}

/**
 * The tokens the budget grows by for the second turns. When the hits with their second turns pass
 * the budget, the last of the first hits gives up `earlier` and `later`, which sit outside the
 * budget, and the budget grows by what that freed, up to the tokens of the second turns. So the
 * response is no longer than before the second turns, and a second turn on the first hits wins
 * over the far turns around the third
 **/
fn room_for_second_turns(
    hits: &mut [Hit],
    costs: &[HitCost],
    budget: usize,
    detailed: usize,
) -> usize {
    let also: usize = costs.iter().map(|cost| cost.also).sum();
    if also == 0 {
        return 0;
    }

    let whole: usize = also
        + costs
            .iter()
            .map(|cost| cost.shown + cost.answer)
            .sum::<usize>();
    if whole <= budget {
        return 0;
    }

    let Some(evidence) = SECOND_TURN_HITS
        .checked_sub(1)
        .filter(|at| *at < detailed)
        .and_then(|at| hits.get_mut(at))
        .and_then(|hit| hit.evidence.as_mut())
    else {
        return 0;
    };
    let freed: usize = evidence
        .earlier
        .drain(..)
        .chain(evidence.later.drain(..))
        .map(|turn| chunk::count_tokens(&turn.text))
        .sum();
    freed.min(also)
}

/**
 * Every hit stays, and the budget decides how much each shows. A hit that does not fit what the
 * hits before it left is served short: `BRIEF_TOKENS` of its snippet from the line that matched,
 * and no neighbouring turns. Before, the first hit that did not fit ended the list, so a search for
 * 10 sessions with turns of 200 tokens returned 8 or 9. The first hit is always whole. A hit that
 * fits only without its second turn gives that up, then the answer after its best turn, and stays
 * whole
 **/
pub(super) fn trim_budget(
    mut hits: Vec<Hit>,
    budget: usize,
    wanted: &HashSet<String>,
    detailed: usize,
    trace: &mut Trace,
) -> Vec<Hit> {
    // Counted once for both passes: the second turns' room drains only turns no count reads
    let costs: Vec<HitCost> = hits
        .iter()
        .enumerate()
        .map(|(at, hit)| HitCost {
            shown: hit_tokens(hit),
            also: also_tokens(hit),
            answer: answer_tokens(hit, at, detailed),
        })
        .collect();
    let budget = budget + room_for_second_turns(&mut hits, &costs, budget, detailed);
    let mut used = 0;
    hits.into_iter()
        .zip(costs)
        .enumerate()
        .map(|(at, (mut hit, cost))| {
            let HitCost {
                shown,
                also,
                answer,
            } = cost;
            // Counting tokens is the slow part of a render, so only a hit that was cut counts again
            let mut cut = false;
            if at > 0 && used + shown > budget {
                shorten(&mut hit, wanted);
                trace.shortened(&hit);
                cut = true;
            } else if at > 0
                && used + shown + also + answer > budget
                && let Some(evidence) = &mut hit.evidence
            {
                if also > 0 {
                    evidence.turn = None;
                    evidence.also = None;
                    evidence.also_list.clear();
                }
                if used + shown + answer > budget {
                    evidence.after = None;
                }
                cut = true;
            }
            used += if cut {
                hit_tokens(&hit) + also_tokens(&hit) + answer_tokens(&hit, at, detailed)
            } else {
                shown + also + answer
            };
            hit
        })
        .collect()
}

/// Cuts a hit to its shortest form, which keeps what names it: the path, title, heading and date
fn shorten(hit: &mut Hit, wanted: &HashSet<String>) {
    let from = best_line(&hit.snippet, wanted).unwrap_or(0);
    let short = chunk::take_tokens(&hit.snippet[from..], BRIEF_TOKENS);
    hit.snippet = if from > 0 {
        format!("…{short}")
    } else {
        short
    };
    if let Some(evidence) = &mut hit.evidence {
        evidence.before = None;
        evidence.after = None;
        evidence.earlier.clear();
        evidence.later.clear();
        evidence.turn = None;
        evidence.also = None;
        evidence.also_list.clear();
    }
}

pub(super) fn hit_from(config: &Config, row: Pooled) -> Hit {
    Hit {
        date: row
            .updated
            .as_deref()
            .and_then(|day| day.get(..10))
            .map(str::to_string),
        id: doc_ref_id(row.db, row.doc_id),
        chunk_id: row.chunk_id,
        url: url_for(config, &row.path),
        path: row.path,
        title: row.title,
        doc_type: row.doc_type,
        scope: row.scope,
        project: row.project,
        status: row.status,
        heading: row.heading,
        snippet: row.snippet,
        score: row.score,
        line: None,
        evidence: None,
        role: None,
        parent: None,
        reruns: row.reruns,
    }
}

/**
 * The line of a note chunk's first text in its file, counted from 1. The stored offset points into
 * the text as it was indexed, so a file that changed since, or one with a secret redacted above
 * the chunk, no longer holds the chunk's first line there and the hit carries no line
 **/
pub(super) fn note_line(config: &Config, conn: &Connection, row: &Pooled) -> Result<Option<usize>> {
    let start: Option<i64> = conn
        .query_row(
            "SELECT byte_start FROM chunks WHERE id = ?",
            [row.chunk_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let text = row.text.trim_start();
    let (Some(start), Some(first)) = (start, text.lines().next()) else {
        return Ok(None);
    };
    let Ok(start) = usize::try_from(start) else {
        return Ok(None);
    };
    let at = start + (row.text.len() - text.len());
    let Ok(file) = session_file(config, &row.path).and_then(|path| Ok(fs::File::open(path)?))
    else {
        return Ok(None);
    };
    let mut head = Vec::new();
    let wanted = u64::try_from(at + first.len()).unwrap_or(u64::MAX);
    if file.take(wanted).read_to_end(&mut head).is_err() {
        return Ok(None);
    }
    let found = head.get(at..).is_some_and(|rest| rest == first.as_bytes());
    Ok(found.then(|| head[..at].split(|byte| *byte == b'\n').count()))
}

/// The session a sub-agent's frontmatter names as its parent, when the caller may read it
pub(super) fn parent_of(
    conn: &Connection,
    db: Db,
    source: &str,
    access: &Access,
) -> Result<Option<Ref>> {
    // An archived parent still names the task the sub-agent worked for
    let every_status = Filters {
        status: Some("any".to_string()),
        ..Filters::default()
    };
    let (filter, filter_args) = filter_sql(&every_status, access);
    let sql = format!(
        "SELECT d.id, d.path, d.title FROM docs d
         WHERE d.source = ? AND d.type = 'session'{filter} LIMIT 1"
    );
    let args = [source.to_string()].into_iter().chain(filter_args);
    let found = conn
        .query_row(&sql, rusqlite::params_from_iter(args), |row| {
            Ok(Ref {
                id: doc_ref_id(db, row.get(0)?),
                path: row.get(1)?,
                title: row.get(2)?,
                kind: None,
            })
        })
        .optional()?;
    Ok(found)
}

/// A raw session file that went missing since the last index still has its distilled notes. The
/// turns around `around` come from a window of the file read within `left`, and past it the
/// evidence is `skipped`
pub(super) fn evidence_for(
    config: &Config,
    conns: &HashMap<Db, Reader>,
    conn: &Connection,
    row: &Pooled,
    around: &Around<'_>,
    access: &Access,
    left: Duration,
) -> Result<Evidence> {
    if left.is_zero() {
        return Ok(Evidence::skipped());
    }

    let source: Option<String> = conn
        .query_row("SELECT source FROM docs WHERE id = ?", [row.doc_id], |r| {
            r.get(0)
        })
        .optional()?
        .flatten();
    let start: Option<i64> = conn
        .query_row(
            "SELECT byte_start FROM chunks WHERE id = ?",
            [around.chunk_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let mut distilled = Vec::new();
    if let Some(source) = source.filter(|source| !source.is_empty()) {
        for db in [Db::Index, Db::Personal] {
            if let Some(conn) = conns.get(&db) {
                distilled.extend(distilled_from(conn, db, &source, access)?);
            }
        }
    }
    distilled.truncate(RELATED_LIMIT);
    let (mut earlier, mut later) = match session_file(config, &row.path) {
        Ok(_) if around.reach == 0 => (Vec::new(), Vec::new()),
        Ok(file) => match turns_within(file, start, around.text.to_string(), around.reach, left) {
            Some(turns) => turns,
            None => return Ok(Evidence::skipped()),
        },
        Err(_) => (Vec::new(), Vec::new()),
    };
    let before = earlier.pop();
    let after = (!later.is_empty()).then(|| later.remove(0));
    Ok(Evidence {
        before,
        after,
        earlier,
        later,
        distilled,
        ..Evidence::default()
    })
}

impl Evidence {
    fn skipped() -> Self {
        Self {
            skipped: true,
            ..Self::default()
        }
    }
}

/// The neighboring turns, read on a thread of their own so a file that never answers cannot hold
/// the search. `None` when `left` runs out, and the thread ends whenever the read does
fn turns_within(
    file: PathBuf,
    start: Option<i64>,
    chunk: String,
    reach: usize,
    left: Duration,
) -> Option<Turns> {
    let (tx, rx) = mpsc::channel();
    let spawned = Builder::new().name("session-turns".into()).spawn(move || {
        let _ = tx.send(turns_around(&file, start, &chunk, reach));
    });
    if spawned.is_err() {
        return None;
    }

    rx.recv_timeout(left).ok()
}

/// Reads `TURN_WINDOW` bytes on each side of the chunk when its offset is known, else the file
fn turns_around(file: &Path, start: Option<i64>, chunk: &str, reach: usize) -> Turns {
    let Some(start) = start.and_then(|start| u64::try_from(start).ok()) else {
        return match fs::read_to_string(file) {
            Ok(body) => neighbor_turns(&strip_marks(&body).text, chunk, reach),
            Err(_) => Turns::default(),
        };
    };
    let from = start.saturating_sub(TURN_WINDOW);
    let len = (start - from) + u64::try_from(chunk.len()).unwrap_or(u64::MAX) + TURN_WINDOW;
    let Ok(mut open) = fs::File::open(file) else {
        return Turns::default();
    };
    let mut bytes = Vec::new();
    if open.seek(SeekFrom::Start(from)).is_err() || open.take(len).read_to_end(&mut bytes).is_err()
    {
        return Turns::default();
    }

    let text = String::from_utf8_lossy(&bytes);
    // A cut in the middle of a line starts the window at the next line
    let window = match (from, text.split_once('\n')) {
        (0, _) | (_, None) => &*text,
        (_, Some((_, rest))) => rest,
    };
    neighbor_turns(&strip_marks(window).text, chunk, reach)
}

pub(super) fn distilled_sql(filter: &str) -> String {
    format!(
        "SELECT d.id, d.path, d.title FROM docs d
         WHERE (d.source = ?1 OR (d.source >= ?2 AND d.source < ?3))
           AND d.path NOT LIKE 'sessions/%'{filter}
         ORDER BY d.path LIMIT {RELATED_LIMIT}"
    )
}

/// A distilled note cites a span of the session as `<agent>:session/<id>#L120-180`
fn distilled_from(conn: &Connection, db: Db, source: &str, access: &Access) -> Result<Vec<Ref>> {
    let (filter, filter_args) = filter_sql(&Filters::default(), access);
    let sql = distilled_sql(&filter);
    // `$` follows `#`, so the range holds exactly the sources that start with `<source>#`
    let mut args = vec![
        source.to_string(),
        format!("{source}#"),
        format!("{source}$"),
    ];
    args.extend(filter_args);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), |row| {
        Ok(Ref {
            id: doc_ref_id(db, row.get(0)?),
            path: row.get(1)?,
            title: row.get(2)?,
            kind: None,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Turns are the `## user` and `## assistant` sections the collector writes. Tool calls and
/// thinking are level 3, so they stay inside the assistant turn they belong to
pub(super) fn neighbor_turns(body: &str, chunk: &str, reach: usize) -> Turns {
    let Some(start) = body.find(chunk) else {
        return Turns::default();
    };
    let end = start + chunk.len();
    // A compaction summary ends the turn before it and is never served, as the index holds none
    let turns: Vec<(usize, String)> = scan::headings(body)
        .into_iter()
        .filter(|h| {
            h.level == 2
                && (matches!(h.text.trim(), "user" | "assistant")
                    || summary_time(&h.text).is_some())
        })
        .map(|h| (h.offset, h.text.trim().to_string()))
        .collect();
    let turn = |i: usize| -> Option<SessionTurn> {
        let (offset, role) = turns.get(i)?;
        if !matches!(role.as_str(), "user" | "assistant") {
            return None;
        }

        let stop = turns.get(i + 1).map_or(body.len(), |(next, _)| *next);
        let section = &body[*offset..stop];
        let text = prose(section.split_once('\n').map_or("", |(_, rest)| rest)).trim();
        // A turn that is only tool calls or thinking says nothing to the reader, so it gives up its slot
        (!text.is_empty()).then(|| SessionTurn {
            role: role.clone(),
            text: chunk::take_tokens(text, TURN_TOKENS),
        })
    };
    let first = turns.iter().rposition(|(offset, _)| *offset <= start);
    let last = turns.iter().rposition(|(offset, _)| *offset < end);
    let mut before: Vec<SessionTurn> = (0..first.unwrap_or(0))
        .rev()
        .filter_map(turn)
        .take(reach)
        .collect();
    before.reverse();
    let after = last.map_or(0, |i| i + 1);
    let after: Vec<SessionTurn> = (after..turns.len()).filter_map(turn).take(reach).collect();
    (before, after)
}

/// True for the `###` sections `session::render_turns` nests in a turn: thinking, a tool call and
/// a failed one. Any other heading is the speaker's own
fn is_nested_section(heading: &Heading) -> bool {
    heading.level == 3 && names_nested_section(&heading.text)
}

fn names_nested_section(heading: &str) -> bool {
    heading == "thinking" || heading.starts_with("tool:") || heading.starts_with("tool error:")
}

/// A turn's text before its first tool or thinking section
pub(super) fn prose(text: &str) -> &str {
    scan::headings(text)
        .into_iter()
        .find(is_nested_section)
        .map_or(text, |heading| &text[..heading.offset])
}

/**
 * The turns of a session chunk. `heading` is the chunk's heading path, which says where its first
 * line sits. The text before the first `## user` or `## assistant` is the tail of a turn that
 * began in the chunk before, so it is a turn too, of a speaker the chunk does not name. It is none
 * when it is the head of the archive, when the chunk starts inside a tool or thinking section,
 * or when it holds no prose
 **/
fn chunk_turns(text: &str, heading: Option<&str>) -> Vec<ChunkTurn> {
    let headings = scan::headings(text);
    let starts: Vec<(usize, &'static str)> = headings
        .iter()
        .filter(|h| h.level == 2)
        .filter_map(|h| match h.text.trim() {
            "user" => Some((h.offset, "user")),
            "assistant" => Some((h.offset, "assistant")),
            _ => None,
        })
        .collect();
    let part = |role: Option<&'static str>, section: Range<usize>, body: usize| {
        let nested = headings
            .iter()
            .find(|h| h.offset >= body && h.offset < section.end && is_nested_section(h))
            .map_or(section.end, |h| h.offset);
        ChunkTurn {
            role,
            prose: body..nested,
            nested: nested..section.end,
            section,
        }
    };
    let mut turns = Vec::new();
    let lead = starts.first().map_or(text.len(), |(offset, _)| *offset);
    let archive_head = headings
        .first()
        .is_some_and(|h| h.level == 1 && text[..h.offset].trim().is_empty());
    let inside_nested = heading
        .and_then(|path| path.rsplit(" / ").next())
        .is_some_and(names_nested_section);
    if !archive_head && !inside_nested {
        let tail = part(None, 0..lead, 0);
        if !text[tail.prose.clone()].trim().is_empty() {
            turns.push(tail);
        }
    }
    for (i, &(start, role)) in starts.iter().enumerate() {
        let end = starts.get(i + 1).map_or(text.len(), |(next, _)| *next);
        let body = text[start..end].find('\n').map_or(end, |at| start + at + 1);
        turns.push(part(Some(role), start..end, body));
    }
    turns
}

/// The identifiers of `named` that `turn` holds only in its tool and thinking sections
fn nested_identifiers<'a>(text: &str, turn: &ChunkTurn, named: &[&'a str]) -> Vec<&'a str> {
    if named.is_empty() || turn.nested.is_empty() {
        return Vec::new();
    }

    let prose = phrase_form(&text[turn.prose.clone()]);
    let nested = phrase_form(&text[turn.nested.clone()]);
    named
        .iter()
        .filter(|word| {
            let phrase = phrase_form(word);
            !prose.contains(&phrase) && nested.contains(&phrase)
        })
        .copied()
        .collect()
}

/// The words a turn is scored by: its prose, and an identifier the query names that only a tool
/// call of the turn holds. A turn with no prose is scored by all of its text
fn turn_words(text: &str, turn: &ChunkTurn, named: &[&str]) -> HashSet<String> {
    let prose = &text[turn.prose.clone()];
    if prose.trim().is_empty() {
        return meaning_words(&text[turn.prose.start..turn.section.end]);
    }

    let mut words = meaning_words(prose);
    for word in nested_identifiers(text, turn, named) {
        words.extend(meaning_words(word));
    }
    words
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "a count of turns needs no more than f64 precision for a weight"
)]
fn rarity(turns: usize, holding: usize) -> f64 {
    (1.0 + turns as f64 / (1.0 + holding as f64)).ln()
}

/// What each word of a query weighs in a turn, and the identifiers the query names
#[derive(Default)]
pub(super) struct TurnWeights<'a> {
    /// In word order, so a sum adds in the same order in every process
    weight: Vec<(String, f64)>,
    named: Vec<&'a str>,
}

impl<'a> TurnWeights<'a> {
    fn new(mut weight: Vec<(String, f64)>, named: Vec<&'a str>) -> Self {
        weight.sort_by(|(left, _), (right, _)| left.cmp(right));
        Self { weight, named }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.weight.is_empty()
    }

    fn score(&self, text: &str, turn: &ChunkTurn) -> f64 {
        self.sum(&turn_words(text, turn, &self.named))
    }

    fn sum(&self, words: &HashSet<String>) -> f64 {
        self.weight
            .iter()
            .filter(|(word, _)| words.contains(word))
            .map(|(_, weight)| weight)
            .sum()
    }
}

/**
 * The turn of each session row's chunk that best matches `query`, with its score, and the weights
 * that scored it. A query word weighs by how rare it is among the turns of the chunks that ranked,
 * over every session row of the search. `None` for a row that is no session, or whose turns hold
 * no query word, as a hit found only by its vector. A turn is scored by its prose: scored whole, a
 * turn won for the words of a file its tool call printed, and the hit then showed that file
 **/
pub(super) fn best_turns<'a>(
    query: &'a str,
    rows: &[Pooled],
) -> (TurnWeights<'a>, Vec<Option<(f64, ChunkTurn)>>) {
    let wanted = meaning_words(query);
    let named = identifier_words(query);
    let turns: Vec<Vec<(ChunkTurn, HashSet<String>)>> = rows
        .iter()
        .map(|row| {
            if wanted.is_empty() || !config::is_session_archive(&row.path) {
                return Vec::new();
            }
            chunk_turns(&row.text, row.heading.as_deref())
                .into_iter()
                .map(|turn| {
                    let words = turn_words(&row.text, &turn, &named);
                    (turn, words)
                })
                .collect()
        })
        .collect();
    let all = turns.iter().map(Vec::len).sum();
    let weight: Vec<(String, f64)> = wanted
        .into_iter()
        .map(|word| {
            let holding = turns
                .iter()
                .flatten()
                .filter(|(_, words)| words.contains(&word))
                .count();
            (word, rarity(all, holding))
        })
        .collect();
    let weights = TurnWeights::new(weight, named);
    let best = turns
        .into_iter()
        .map(|row| {
            let mut best: Option<(f64, ChunkTurn)> = None;
            for (turn, words) in row {
                let score = weights.sum(&words);
                if score > 0.0 && best.as_ref().is_none_or(|(top, _)| score > *top) {
                    best = Some((score, turn));
                }
            }
            best
        })
        .collect();
    (weights, best)
}

/// False once the evidence deadline has passed, and the hit then serves from the chunk that ranked
pub(super) fn reads_session(started: Instant) -> bool {
    #[cfg(test)]
    if RANKED_CHUNK_ONLY.with(Cell::get) {
        return false;
    }

    !EVIDENCE_ENDS.saturating_sub(spent(started)).is_zero()
}

#[cfg(test)]
thread_local! {
    /// A test sets it to serve as before the session was read, to compare the two
    pub(super) static RANKED_CHUNK_ONLY: Cell<bool> = const { Cell::new(false) };
    /// The session reads of this thread's searches
    pub(super) static SESSION_READS: Cell<usize> = const { Cell::new(0) };
}

/**
 * The `SESSION_READ_CHUNKS` chunks of the row's session nearest to the chunk that ranked, in
 * session order, in one query. The inner select chooses them from the `(doc_id, ordinal)` index
 * alone, so only the chosen rows' text is read, not the up to 31 rows in reach. The grants filter
 * the doc in that select: chunks carry no access of their own, a chunk is readable when its doc
 * is. Empty when a chunk has no offset yet, since the offsets tell which turns two overlapping
 * chunks share
 **/
pub(super) fn session_chunks(
    conn: &Connection,
    row: &Pooled,
    access: &Access,
) -> Result<Vec<SessionChunk>> {
    #[cfg(test)]
    SESSION_READS.with(|reads| reads.set(reads.get() + 1));
    let (grant, grant_args) = access.sql();
    let sql = session_chunks_sql(&grant);
    let mut args = vec![Value::Integer(row.chunk_id), Value::Integer(row.doc_id)];
    args.extend(grant_args.into_iter().map(Value::Text));
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<i64>>(3)?,
        ))
    })?;
    let mut chunks = Vec::new();
    for row in rows {
        let (id, heading, text, start) = row?;
        let Some(start) = start else {
            return Ok(Vec::new());
        };
        chunks.push(SessionChunk {
            id,
            heading,
            text,
            start,
        });
    }
    chunks.sort_by_key(|chunk| chunk.start);
    Ok(chunks)
}

/// The query of `session_chunks`, with the caller's grant on `d`
pub(super) fn session_chunks_sql(grant: &str) -> String {
    let reach = SESSION_READ_CHUNKS - 1;
    format!(
        "SELECT c.id, c.heading, c.text, c.byte_start
         FROM (SELECT n.id, abs(n.ordinal - hit.at) AS gap, n.ordinal
               FROM (SELECT ordinal AS at FROM chunks WHERE id = ?1) hit, chunks n
               JOIN docs d ON d.id = n.doc_id
               WHERE n.doc_id = ?2
                   AND n.ordinal BETWEEN hit.at - {reach} AND hit.at + {reach}{grant}
               ORDER BY gap, n.ordinal LIMIT {SESSION_READ_CHUNKS}) near
         JOIN chunks c ON c.id = near.id
         ORDER BY near.gap, near.ordinal"
    )
}

/// A turn of a session, which two overlapping chunks can each hold a part of
struct WholeTurn {
    /// Where its heading sits in the archive
    offset: i64,
    role: Option<&'static str>,
    prose: bool,
}

/// One chunk's part of a turn, with its score
struct TurnPart {
    /// Its chunk's index in the session's chunks
    chunk: usize,
    turn: ChunkTurn,
    score: f64,
    /// Its turn's index in the session's turns
    of: usize,
}

/**
 * The turns a session hit serves, chosen among the turns of `chunks`, the chunks of its session.
 * `ranked` is the best turn of the chunk that ranked, and it stays the best turn unless a turn of
 * another chunk scores more, so a hit whose own chunk holds the best turn serves what it served
 * before the session was read. `gap` is set for a hit that may serve a second turn: the turn that
 * scores most among those with at least `SECOND_TURN_SHARE` of the best turn's score and `gap`
 * turns with prose between them and the best turn, so it is none of the turns shown around it.
 * With no chunks, the hit serves the turn that ranked
 **/
pub(super) fn serving(
    row: &Pooled,
    ranked: Option<(f64, ChunkTurn)>,
    chunks: &[SessionChunk],
    weights: &TurnWeights<'_>,
    gap: Option<usize>,
) -> Serving {
    let session = session_parts(chunks, weights);
    let SessionParts { turns, parts } = &session;
    let own = ranked.as_ref().and_then(|(_, turn)| {
        parts
            .iter()
            .find(|part| chunks[part.chunk].id == row.chunk_id && part.turn == *turn)
    });
    // The chunks do not hold the turn that ranked, so they are not the session the row was read from
    if ranked.is_some() && own.is_none() {
        let best = ranked.map(|(_, turn)| Picked {
            chunk_id: row.chunk_id,
            text: row.text.clone(),
            role: turn.role,
            turn,
            at: 1,
        });
        return Serving {
            best,
            also: None,
            parts: session,
        };
    }

    let mut best = own;
    for part in parts {
        if part.score > best.map_or(0.0, |best| best.score) {
            best = Some(part);
        }
    }
    let picked = |part: &TurnPart| part.picked(chunks, turns);
    let mut also: Option<&TurnPart> = None;
    if let (Some(gap), Some(best)) = (gap, best) {
        for part in parts {
            let (first, last) = (part.of.min(best.of), part.of.max(best.of));
            let apart = first < last
                && turns[first + 1..last]
                    .iter()
                    .filter(|turn| turn.prose)
                    .count()
                    >= gap;
            if apart
                && part.score >= SECOND_TURN_SHARE * best.score
                && also.is_none_or(|also| part.score > also.score)
            {
                also = Some(part);
            }
        }
    }
    let (best, also) = (best.map(picked), also.map(picked));
    Serving {
        best,
        also,
        parts: session,
    }
}

impl TurnPart {
    fn picked(&self, chunks: &[SessionChunk], turns: &[WholeTurn]) -> Picked {
        let chunk = &chunks[self.chunk];
        Picked {
            chunk_id: chunk.id,
            text: chunk.text.clone(),
            turn: self.turn.clone(),
            role: turns[self.of].role,
            at: self.of + 1,
        }
    }
}

/// The turns of a session's chunks in session order, and each chunk's part of each with its score
pub(super) struct SessionParts {
    turns: Vec<WholeTurn>,
    parts: Vec<TurnPart>,
}

/// The `SessionParts` of `chunks`
fn session_parts(chunks: &[SessionChunk], weights: &TurnWeights<'_>) -> SessionParts {
    let mut turns: Vec<WholeTurn> = Vec::new();
    let mut parts: Vec<TurnPart> = Vec::new();
    for (at, chunk) in chunks.iter().enumerate() {
        for turn in chunk_turns(&chunk.text, chunk.heading.as_deref()) {
            let offset = chunk
                .start
                .saturating_add(i64::try_from(turn.section.start).unwrap_or(i64::MAX));
            // A heading two chunks share is one turn, and a tail belongs to the turn before it
            let of = turns
                .iter()
                .rposition(|whole| whole.offset <= offset)
                .filter(|at| turn.role.is_none() || turns[*at].offset == offset)
                .unwrap_or_else(|| {
                    turns.push(WholeTurn {
                        offset,
                        role: turn.role,
                        prose: false,
                    });
                    turns.len() - 1
                });
            turns[of].prose |= !chunk.text[turn.prose.clone()].trim().is_empty();
            let score = weights.score(&chunk.text, &turn);
            parts.push(TurnPart {
                chunk: at,
                turn,
                score,
                of,
            });
        }
    }
    SessionParts { turns, parts }
}

/// Sets the further turns of a hit in session order, one as `also` and several as `also_list`
pub(super) fn place_further(
    evidence: &mut Evidence,
    best: Option<usize>,
    mut placed: Vec<PlacedTurn>,
) {
    placed.sort_by_key(|turn| turn.turn);
    evidence.turn = best.filter(|_| !placed.is_empty());
    evidence.also = None;
    evidence.also_list.clear();
    if placed.len() == 1 {
        evidence.also = placed.pop();
    } else {
        evidence.also_list = placed;
    }
}

/// A turn with prose of a read session that holds a word of the query
struct ProseTurn<'c> {
    chunk: &'c SessionChunk,
    turn: ChunkTurn,
    role: Option<&'static str>,
    /// Its turn's index in the session's turns
    of: usize,
    /// Its place among the session's turns with prose
    at: usize,
    score: f64,
}

/// The turns with prose of a session's `chunks` that hold a word of the query, in session order,
/// from the `session` parts its hit scored. A turn two chunks hold is the part that scores most
fn prose_turns<'c>(chunks: &'c [SessionChunk], session: &SessionParts) -> Vec<ProseTurn<'c>> {
    let SessionParts { turns, parts } = session;
    let mut out: Vec<ProseTurn<'c>> = Vec::new();
    for part in parts {
        let chunk = &chunks[part.chunk];
        if part.score <= 0.0 || chunk.text[part.turn.prose.clone()].trim().is_empty() {
            continue;
        }

        match out.iter_mut().find(|other| other.of == part.of) {
            Some(other) if part.score > other.score => {
                other.chunk = chunk;
                other.turn = part.turn.clone();
                other.score = part.score;
            }
            Some(_) => {}
            None => out.push(ProseTurn {
                chunk,
                role: turns[part.of].role,
                of: part.of,
                at: turns[..part.of].iter().filter(|turn| turn.prose).count(),
                score: part.score,
                turn: part.turn.clone(),
            }),
        }
    }
    out.sort_by_key(|turn| turn.of);
    out
}

/// A candidate turn of the pick, as the choice sees it
#[derive(Debug, Clone, Copy, PartialEq)]
struct PickTurn {
    /// The rank of its session's hit, from 0
    session: usize,
    /// Its place among the prose turns of the session, so two turns one apart are adjacent
    at: usize,
    score: f64,
    /// What it costs to serve, after its cap, which the tests set and the search counts as it picks
    #[cfg(test)]
    tokens: usize,
    /// The best turn of a hit, which is served whatever the budget
    keep: bool,
}

/// A candidate turn of the pick with the text it would serve
struct PickCandidate<'c> {
    db: Db,
    turn: ProseTurn<'c>,
    seen: PickTurn,
    text: String,
}

/// The items of `all` at the indexes `keep`, in that order
pub(super) fn taken<T>(all: Vec<T>, keep: &[usize]) -> Vec<T> {
    let mut slots: Vec<Option<T>> = all.into_iter().map(Some).collect();
    keep.iter().filter_map(|&at| slots[at].take()).collect()
}

/**
 * The hits serve the turns `pick_turns` chooses among every prose turn of the sessions in `read`,
 * inside the budget, each scored by its words and its vector. A hit keeps its best turn as its
 * snippet, and the other chosen turns of its session go to it in session order
 **/
pub(super) fn serve_pick(
    hits: &mut [Hit],
    read: &[ReadSession],
    ask: &PickAsk<'_>,
    laps: &mut Laps,
) -> (TurnScores, usize) {
    let mut found: Vec<PickCandidate<'_>> = Vec::new();
    for session in read {
        // Chunks without the best turn's chunk are not the session it was chosen from
        let Some(best) = session
            .best
            .as_ref()
            .filter(|best| session.chunks.iter().any(|chunk| chunk.id == best.chunk_id))
        else {
            continue;
        };
        for turn in prose_turns(&session.chunks, &session.parts) {
            let seen = PickTurn {
                session: session.hit,
                at: turn.at,
                score: turn.score,
                #[cfg(test)]
                tokens: 0,
                keep: best.at == turn.of + 1,
            };
            found.push(PickCandidate {
                db: session.db,
                turn,
                seen,
                text: String::new(),
            });
        }
    }
    laps.lap("pick.turns");
    // A search with no session to pick from pays nothing for the pick
    if found.is_empty() {
        return (TurnScores::default(), 0);
    }

    let seen = |turns: &[PickCandidate<'_>]| -> Vec<PickTurn> {
        turns.iter().map(|turn| turn.seen).collect()
    };
    let top = top_turns(&seen(&found), PICK_TURNS);
    let mut turns = taken(found, &top);
    laps.lap("pick.cut");

    let words: Vec<f64> = turns.iter().map(|turn| turn.seen.score).collect();
    let vectors = turn_vectors(&turns, ask);
    let by_vector = vectors.iter().flatten().count();
    let scores = TurnScores {
        vector: by_vector,
        words: vectors.len() - by_vector,
    };
    for (turn, score) in turns.iter_mut().zip(mix_scores(&words, &vectors)) {
        turn.seen.score = score;
    }
    laps.lap("pick.vectors");

    let mut fixed = 0;
    for (at, hit) in hits.iter().enumerate() {
        let kept = turns
            .iter()
            .any(|turn| turn.seen.keep && turn.seen.session == at);
        // A kept turn is the hit's snippet and is counted as a turn, so the hit adds only its names
        fixed += if kept {
            name_tokens(hit)
        } else {
            hit_tokens(hit)
        };
    }
    let room = TOKEN_BUDGET.saturating_sub(fixed);
    let mut cut = 0;
    let spans = pick_turns_by(&seen(&turns), room, |at| {
        let turn = &mut turns[at];
        // A kept turn is the hit's snippet, which is already cut
        if turn.seen.keep {
            return chunk::count_tokens(&hits[turn.seen.session].snippet);
        }

        cut += 1;
        let part = &turn.turn;
        let (text, tokens) = counted_snippet(&part.chunk.text, &part.turn, ask.query, ask.wanted);
        turn.text = text;
        tokens
    });
    laps.lap("pick.cut");
    let chosen: Vec<&PickCandidate<'_>> =
        spans.into_iter().flatten().map(|at| &turns[at]).collect();

    for (at, hit) in hits.iter_mut().enumerate() {
        let mut mine: Vec<&PickCandidate<'_>> = chosen
            .iter()
            .copied()
            .filter(|turn| turn.seen.session == at)
            .collect();
        mine.retain(|turn| !turn.seen.keep);
        let lead = read
            .iter()
            .find(|session| session.hit == at)
            .and_then(|session| session.best.as_ref())
            .map(|best| best.at);
        let Some(evidence) = hit.evidence.as_mut().filter(|evidence| !evidence.skipped) else {
            continue;
        };
        let placed = mine
            .iter()
            .map(|turn| PlacedTurn {
                turn: turn.turn.of + 1,
                role: turn.turn.role.map(str::to_string),
                text: turn.text.clone(),
            })
            .collect();
        place_further(evidence, lead, placed);
    }
    laps.lap("pick.choose");
    (scores, cut)
}

/**
 * The turns a search serves when it fills `room` tokens with the best turns of every session it
 * read. A turn with `keep` is served whatever it costs, so no first hit comes back empty. The
 * others are taken best score first, the better hit first among equals, while they fit. The
 * result is spans in session order, as indexes of `turns`: the turns of one session that sit side
 * by side are one span.
 *
 * `tokens` cuts a turn and counts it, and runs only for the kept turns and for the others the
 * loop reaches. No score depends on the cut, so the order is known before any cut. The loop
 * stops once the room is full: a turn the pick can add holds prose, its cut is not empty and
 * costs one token at least, so none of the turns left would fit. Short of that it reaches every
 * turn, since a smaller one may fit after one that did not, and chooses what counting all of them
 * first chose, which `the_lazy_pick_chooses_what_the_eager_pick_chose` checks
 **/
fn pick_turns_by(
    turns: &[PickTurn],
    room: usize,
    mut tokens: impl FnMut(usize) -> usize,
) -> Vec<Vec<usize>> {
    let mut chosen: Vec<usize> = (0..turns.len()).filter(|&at| turns[at].keep).collect();
    let mut used: usize = chosen.iter().map(|&at| tokens(at)).sum();
    let mut rest: Vec<usize> = (0..turns.len()).filter(|&at| !turns[at].keep).collect();
    rest.sort_by(|&a, &b| {
        turns[b]
            .score
            .total_cmp(&turns[a].score)
            .then_with(|| turns[a].session.cmp(&turns[b].session))
            .then_with(|| turns[a].at.cmp(&turns[b].at))
    });
    for at in rest {
        if used >= room {
            break;
        }

        let cost = tokens(at);
        if used + cost <= room {
            used += cost;
            chosen.push(at);
        }
    }
    chosen.sort_by_key(|&at| (turns[at].session, turns[at].at));
    let mut spans: Vec<Vec<usize>> = Vec::new();
    for at in chosen {
        let turn = &turns[at];
        match spans.last_mut() {
            Some(span)
                if span.last().is_some_and(|&last| {
                    turns[last].session == turn.session && turns[last].at + 1 == turn.at
                }) =>
            {
                span.push(at);
            }
            _ => spans.push(vec![at]),
        }
    }
    spans
}

/// `pick_turns_by` with the tokens the tests give each turn
#[cfg(test)]
fn pick_turns(turns: &[PickTurn], room: usize) -> Vec<Vec<usize>> {
    pick_turns_by(turns, room, |at| turns[at].tokens)
}

/// The candidates of the pick: every turn with `keep`, and the best of the others by score until
/// there are `most`, as indexes of `turns` in their order
fn top_turns(turns: &[PickTurn], most: usize) -> Vec<usize> {
    let mut top: Vec<usize> = (0..turns.len()).filter(|&at| turns[at].keep).collect();
    let mut rest: Vec<usize> = (0..turns.len()).filter(|&at| !turns[at].keep).collect();
    rest.sort_by(|&a, &b| {
        turns[b]
            .score
            .total_cmp(&turns[a].score)
            .then_with(|| a.cmp(&b))
    });
    top.extend(rest.into_iter().take(most.saturating_sub(top.len())));
    top.sort_unstable();
    top
}

/**
 * One score per turn from its word score and its vector score, each scaled to 0 to 1 over the
 * turns: the word scores by the best of them, the vector scores from the lowest to the highest.
 * The two add with `VECTOR_WEIGHT` as the vector's share. A turn with no vector score takes its
 * scaled word score in its place, so with no vectors the order is the word order
 **/
pub(super) fn mix_scores(words: &[f64], vectors: &[Option<f32>]) -> Vec<f64> {
    let top = words.iter().copied().fold(0.0, f64::max);
    let known = vectors.iter().flatten().map(|&score| f64::from(score));
    let low = known.clone().fold(f64::INFINITY, f64::min);
    let high = known.fold(f64::NEG_INFINITY, f64::max);
    words
        .iter()
        .enumerate()
        .map(|(at, &score)| {
            let word = if top > 0.0 { score / top } else { 0.0 };
            let vector = match vectors.get(at).copied().flatten() {
                Some(score) if high > low => (f64::from(score) - low) / (high - low),
                Some(_) => 1.0,
                None => word,
            };
            (1.0 - VECTOR_WEIGHT) * word + VECTOR_WEIGHT * vector
        })
        .collect()
}

/// The best score of the windows of a chunk that `span` of its text overlaps, given where each
/// window starts and its score. None when the two do not match, as for text cut another way
fn span_score(starts: &[usize], scores: &[f32], span: Range<usize>) -> Option<f32> {
    if starts.len() != scores.len() || starts.first() != Some(&0) {
        return None;
    }

    let end = span.end.max(span.start + 1);
    (0..starts.len())
        .filter(|&at| {
            let next = starts.get(at + 1).copied().unwrap_or(usize::MAX);
            starts[at] < end && next > span.start
        })
        .map(|at| scores[at])
        .reduce(f32::max)
}

/**
 * The vector score of each turn, the best cosine to the query of the windows of its chunk that
 * its part overlaps, found by cutting the chunk's text as the embedder cut it. None with no query
 * vector, for a chunk with no vector of the model in memory, or one whose windows do not match
 * its rows
 **/
fn turn_vectors(turns: &[PickCandidate<'_>], ask: &PickAsk<'_>) -> Vec<Option<f32>> {
    let Some(query) = ask.query_vec else {
        return vec![None; turns.len()];
    };
    let mut windows: HashMap<(Db, i64), Vec<f32>> = HashMap::new();
    for (db, path) in ask.paths {
        let mut ids: Vec<i64> = turns
            .iter()
            .filter(|turn| turn.db == *db)
            .map(|turn| turn.turn.chunk.id)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            continue;
        }

        match vector::window_scores(path, query, &ids) {
            Ok(found) => windows.extend(found.into_iter().map(|(id, scores)| ((*db, id), scores))),
            Err(err) => eprintln!("turn vectors: {}: {err:#}", path.display()),
        }
    }
    let mut starts: HashMap<(Db, i64), Vec<usize>> = HashMap::new();
    turns
        .iter()
        .map(|turn| {
            let chunk = turn.turn.chunk;
            let scores = windows.get(&(turn.db, chunk.id))?;
            if let [one] = scores.as_slice() {
                return Some(*one);
            }
            let starts = starts
                .entry((turn.db, chunk.id))
                .or_insert_with(|| window_starts(turn.db, chunk.id, &chunk.text));
            span_score(starts, scores, turn.turn.turn.section.clone())
        })
        .collect()
}

/// A chunk's window starts, and the length and hash of the text they were cut from
type KnownStarts = HashMap<(Db, i64), (usize, u64, Vec<usize>)>;

/// The chunks whose window starts a thread keeps, about 200 kB. Past it the thread starts over
const STARTS_KEPT: usize = 2048;

thread_local! {
    pub(super) static STARTS: RefCell<KnownStarts> = RefCell::new(HashMap::new());
}

#[cfg(test)]
thread_local! {
    /// The chunks this thread cut into windows, for the tests of the cache
    pub(super) static STARTS_CUT: Cell<usize> = const { Cell::new(0) };
}

/**
 * `embed::window_starts` of a chunk, kept on this thread, since cutting the chunk again costs a
 * tokenizer pass and the next search reads the same sessions. The starts are a function of the
 * text alone, so a kept entry is used only for the same length and hash of the text: an edit
 * makes a new text, and a chunk id taken again by another text misses too. Each search thread
 * keeps its own, so no read waits on another
 **/
fn window_starts(db: Db, chunk_id: i64, text: &str) -> Vec<usize> {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    let print = (text.len(), hasher.finish());
    let kept = STARTS.with(|known| {
        known
            .borrow()
            .get(&(db, chunk_id))
            .filter(|(len, hash, _)| (*len, *hash) == print)
            .map(|(_, _, starts)| starts.clone())
    });
    if let Some(starts) = kept {
        return starts;
    }

    #[cfg(test)]
    STARTS_CUT.with(|cut| cut.set(cut.get() + 1));
    let starts = embed::window_starts(text);
    STARTS.with(|known| {
        let mut known = known.borrow_mut();
        if known.len() >= STARTS_KEPT {
            known.clear();
        }
        known.insert((db, chunk_id), (print.0, print.1, starts.clone()));
    });
    starts
}

/// `body` clipped like a neighbouring turn
#[cfg(test)]
fn clip_turn(body: &str, wanted: &HashSet<String>) -> String {
    clip_counted(body, wanted).0
}

/// `body` clipped like a neighbouring turn, with its tokens when the clip is the whole trimmed body,
/// which the cut counted
fn clip_counted(body: &str, wanted: &HashSet<String>) -> (String, Option<usize>) {
    let body = body.trim();
    // A long turn starts at the line with the most query words, so the clip shows what matched
    if let Some(at) = best_line(body, wanted)
        && chunk::count_tokens(&body[..at]) > TURN_TOKENS / 2
    {
        let clip = format!("…{}", chunk::take_tokens(&body[at..], TURN_TOKENS));
        return (clip, None);
    }
    chunk::take_tokens_counted(body, TURN_TOKENS)
}

/// What a best turn shows: its prose, and for an identifier of the query that only a tool call
/// holds, the first line that holds it. A turn with no prose shows its tool calls
pub(super) fn turn_snippet(
    text: &str,
    turn: &ChunkTurn,
    query: &str,
    wanted: &HashSet<String>,
) -> String {
    cut_turn(text, turn, query, wanted).0
}

/// `turn_snippet` and its tokens. A turn served whole was counted by its cut, so only a clipped one
/// counts again
fn counted_snippet(
    text: &str,
    turn: &ChunkTurn,
    query: &str,
    wanted: &HashSet<String>,
) -> (String, usize) {
    let (shown, tokens) = cut_turn(text, turn, query, wanted);
    let tokens = tokens.unwrap_or_else(|| chunk::count_tokens(&shown));
    (shown, tokens)
}

/// `turn_snippet`, with its tokens when the cut already counted them
fn cut_turn(
    text: &str,
    turn: &ChunkTurn,
    query: &str,
    wanted: &HashSet<String>,
) -> (String, Option<usize>) {
    let prose = &text[turn.prose.clone()];
    if prose.trim().is_empty() {
        return clip_counted(&text[turn.prose.start..turn.section.end], wanted);
    }

    let (mut shown, mut tokens) = clip_counted(prose, wanted);
    for word in nested_identifiers(text, turn, &identifier_words(query)) {
        let phrase = phrase_form(word);
        let line = text[turn.nested.clone()]
            .lines()
            .find(|line| phrase_form(line).contains(&phrase));
        if let Some(line) = line {
            let cut = chunk::take_tokens(line.trim(), TOOL_LINE_TOKENS);
            let _ = write!(shown, "\n…{cut}");
            tokens = None;
        }
    }
    (shown, tokens)
}

/// The turns before a hit, oldest first, and the turns after it
type Turns = (Vec<SessionTurn>, Vec<SessionTurn>);

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::HashSet;

    use super::{
        PickTurn, STARTS_CUT, TurnWeights, Turns, clip_turn, mix_scores, neighbor_turns,
        pick_turns, pick_turns_by, span_score, top_turns, window_starts,
    };

    use crate::ml::embed;
    use crate::read::search::{SessionTurn, meaning_words};
    use crate::store::sqlite::Db;

    #[test]
    fn a_long_turn_is_clipped_at_the_line_that_matched() {
        let filler = "we talked about the release plan and the next steps for a while\n".repeat(40);
        let body = format!("\n{filler}The kayak trip was in May.\n{filler}");
        let wanted = meaning_words("when was the kayak trip");
        let shown = clip_turn(&body, &wanted);
        assert!(shown.starts_with("…The kayak trip was in May."), "{shown}");
        let short = clip_turn("\nthe kayak trip\n", &wanted);
        assert_eq!(short, "the kayak trip");
    }

    #[test]
    fn mix_scores_scales_both_scores_and_weighs_the_vector_by_its_share() {
        let words = [4.0, 2.0, 1.0];
        let vectors = [Some(0.2), Some(0.6), None];
        // Words scale to 1, 0.5 and 0.25, vectors to 0 and 1, and the third takes its words
        assert_eq!(mix_scores(&words, &vectors), [0.5, 0.75, 0.25]);
        // One vector score alone, or several equal, scale to 1
        assert_eq!(mix_scores(&[2.0, 1.0], &[None, Some(0.3)]), [1.0, 0.75]);
        assert_eq!(mix_scores(&[], &[]), Vec::<f64>::new());
    }

    #[test]
    fn a_span_scores_as_the_best_window_it_overlaps() {
        let starts = [0, 100, 200];
        let scores = [0.1, 0.7, 0.3];
        assert_eq!(span_score(&starts, &scores, 10..50), Some(0.1));
        assert_eq!(span_score(&starts, &scores, 150..250), Some(0.7));
        assert_eq!(span_score(&starts, &scores, 200..900), Some(0.3));
        // A span that starts where a window starts is in that window alone
        assert_eq!(span_score(&starts, &scores, 100..200), Some(0.7));
        assert_eq!(span_score(&starts, &scores, 99..101), Some(0.7));
        assert_eq!(span_score(&starts, &scores, 5..5), Some(0.1));
        // Windows that do not match the rows are no score
        assert_eq!(span_score(&starts, &scores[..2], 10..50), None);
        assert_eq!(span_score(&[5], &[0.4], 10..50), None);
        assert_eq!(span_score(&[0], &[0.4], 10..50), Some(0.4));
    }

    fn pick_turn(session: usize, at: usize, score: f64, tokens: usize) -> PickTurn {
        PickTurn {
            session,
            at,
            score,
            tokens,
            keep: false,
        }
    }

    fn kept_turn(session: usize, at: usize, score: f64, tokens: usize) -> PickTurn {
        PickTurn {
            keep: true,
            ..pick_turn(session, at, score, tokens)
        }
    }

    #[test]
    fn the_pick_keeps_a_turn_of_each_first_hit_and_fills_the_room_with_the_best() {
        let turns = [
            kept_turn(0, 3, 2.0, 40),
            pick_turn(0, 4, 5.0, 30),
            pick_turn(0, 8, 1.0, 30),
            kept_turn(1, 0, 1.5, 40),
            pick_turn(2, 1, 4.0, 30),
            pick_turn(2, 5, 3.0, 100),
            pick_turn(2, 6, 0.5, 10),
        ];
        // 80 for the kept turns, then 5.0 and 4.0. 3.0 and 1.0 do not fit, 0.5 does
        assert_eq!(
            pick_turns(&turns, 150),
            [vec![0, 1], vec![3], vec![4], vec![6]]
        );
        // The kept turns are served even when the room is gone
        assert_eq!(pick_turns(&turns, 0), [vec![0], vec![3]]);
        // With room for all, the turns side by side are one span and the far one is its own
        assert_eq!(
            pick_turns(&turns, 1000),
            [vec![0, 1], vec![2], vec![3], vec![4], vec![5, 6]]
        );
        // Several sessions come before a weak turn of the first, and equal scores go to the better hit
        let spread = [
            kept_turn(0, 0, 3.0, 50),
            pick_turn(0, 2, 1.0, 50),
            pick_turn(0, 4, 1.0, 50),
            pick_turn(1, 7, 2.9, 50),
            pick_turn(2, 1, 2.8, 50),
        ];
        assert_eq!(pick_turns(&spread, 150), [vec![0], vec![3], vec![4]]);
        let equal = [pick_turn(1, 0, 1.0, 50), pick_turn(0, 5, 1.0, 50)];
        assert_eq!(pick_turns(&equal, 50), [vec![1]]);
    }

    #[test]
    fn the_pick_cuts_the_kept_turns_and_the_best_of_the_rest() {
        let turns = [
            pick_turn(0, 0, 1.0, 10),
            kept_turn(0, 1, 0.5, 10),
            pick_turn(1, 0, 3.0, 10),
            pick_turn(1, 1, 2.0, 10),
            kept_turn(2, 0, 0.1, 10),
        ];
        assert_eq!(top_turns(&turns, 3), [1, 2, 4]);
        assert_eq!(top_turns(&turns, 4), [1, 2, 3, 4]);
        // The kept turns stay when they alone pass the count
        assert_eq!(top_turns(&turns, 1), [1, 4]);
        assert_eq!(top_turns(&turns, 40), [0, 1, 2, 3, 4]);
    }

    /// The pick as it ran before it cut lazily, with every turn counted first
    fn eager_pick(turns: &[PickTurn], room: usize) -> Vec<Vec<usize>> {
        let mut chosen: Vec<usize> = (0..turns.len()).filter(|&at| turns[at].keep).collect();
        let mut used: usize = chosen.iter().map(|&at| turns[at].tokens).sum();
        let mut rest: Vec<usize> = (0..turns.len()).filter(|&at| !turns[at].keep).collect();
        rest.sort_by(|&a, &b| {
            turns[b]
                .score
                .total_cmp(&turns[a].score)
                .then_with(|| turns[a].session.cmp(&turns[b].session))
                .then_with(|| turns[a].at.cmp(&turns[b].at))
        });
        for at in rest {
            if used + turns[at].tokens <= room {
                used += turns[at].tokens;
                chosen.push(at);
            }
        }
        chosen.sort_by_key(|&at| (turns[at].session, turns[at].at));
        let mut spans: Vec<Vec<usize>> = Vec::new();
        for at in chosen {
            let turn = &turns[at];
            match spans.last_mut() {
                Some(span)
                    if span.last().is_some_and(|&last| {
                        turns[last].session == turn.session && turns[last].at + 1 == turn.at
                    }) =>
                {
                    span.push(at);
                }
                _ => spans.push(vec![at]),
            }
        }
        spans
    }

    /// The lazy pick's spans, and the turns it cut that are not kept
    fn lazy_pick(turns: &[PickTurn], room: usize) -> (Vec<Vec<usize>>, usize) {
        let mut cut = 0;
        let spans = pick_turns_by(turns, room, |at| {
            cut += usize::from(!turns[at].keep);
            turns[at].tokens
        });
        (spans, cut)
    }

    #[test]
    fn a_turn_scores_the_same_bits_whatever_order_its_words_come_in() {
        // Tenths add to a different last bit in a different order
        let weighed: Vec<(String, f64)> = (1..=9_u32)
            .map(|at| (format!("word{at}"), f64::from(at) / 10.0))
            .collect();
        let forward = TurnWeights::new(weighed.clone(), Vec::new());
        let backward = TurnWeights::new(weighed.iter().rev().cloned().collect(), Vec::new());
        let mut sums: Vec<u64> = Vec::new();
        for round in 0..64 {
            // Each set hashes with its own keys, as the sets of two processes do
            let mut words: HashSet<String> = HashSet::new();
            for at in 0..weighed.len() {
                words.insert(weighed[(at + round) % weighed.len()].0.clone());
            }
            words.insert("unweighed".to_string());
            sums.push(forward.sum(&words).to_bits());
            sums.push(backward.sum(&words).to_bits());
        }
        sums.dedup();
        assert_eq!(sums.len(), 1, "{sums:?}");
    }

    #[test]
    fn the_lazy_pick_chooses_what_the_eager_pick_chose() {
        // Turns that do not fit, each followed by a smaller one that does
        let turns = [
            kept_turn(0, 0, 1.0, 120),
            pick_turn(0, 2, 0.9, 300),
            pick_turn(1, 0, 0.8, 50),
            pick_turn(1, 4, 0.7, 400),
            pick_turn(2, 1, 0.6, 20),
            pick_turn(2, 3, 0.5, 30),
            kept_turn(3, 0, 0.4, 10),
        ];
        for room in [0, 100, 130, 180, 199, 200, 230, 500, 1000] {
            let (lazy, cut) = lazy_pick(&turns, room);
            assert_eq!(lazy, eager_pick(&turns, room), "room {room}");
            assert!(cut <= 5, "room {room}: {cut}");
        }
        // The kept turns fill the room, so no other turn is cut
        assert_eq!(lazy_pick(&turns, 130), (eager_pick(&turns, 130), 0));
        // 300 and 400 do not fit, 50 and 20 do and fill it, so 30 is never cut
        assert_eq!(lazy_pick(&turns, 200), (eager_pick(&turns, 200), 4));

        // Many turns of mixed sizes, with ties, as many as the pick takes
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = |below: u64| -> u64 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        let mut stopped = 0;
        for round in 0..400 {
            let count = 1 + usize::try_from(next(250)).unwrap();
            let sessions = 1 + next(15);
            let turns: Vec<PickTurn> = (0..count)
                .map(|at| {
                    let session = usize::try_from(next(sessions)).unwrap();
                    let score = f64::from(u32::try_from(next(12)).unwrap()) / 4.0;
                    // Short turns and turns past the cap, at least one token each as a cut is
                    let most = if next(3) == 0 { 400 } else { 40 };
                    let tokens = 1 + usize::try_from(next(most)).unwrap();
                    PickTurn {
                        session,
                        at,
                        score,
                        tokens,
                        keep: next(8) == 0,
                    }
                })
                .collect();
            let room = usize::try_from(next(2500)).unwrap();
            let (lazy, cut) = lazy_pick(&turns, room);
            assert_eq!(lazy, eager_pick(&turns, room), "round {round}, room {room}");
            let others = turns.iter().filter(|turn| !turn.keep).count();
            assert!(cut <= others, "round {round}: {cut} of {others}");
            stopped += usize::from(cut < others);
        }
        // The rounds include rooms that fill before the last turn
        assert!(stopped > 0, "no round stopped early");
    }

    #[test]
    fn window_starts_are_kept_for_the_text_they_were_cut_from() {
        let old = "kayak ".repeat(1200);
        let new = "kayakpaddle ".repeat(1200);
        let cut = || STARTS_CUT.with(Cell::get);
        let first = cut();
        assert_eq!(
            window_starts(Db::Index, 7, &old),
            embed::window_starts(&old)
        );
        assert_eq!(
            window_starts(Db::Index, 7, &old),
            embed::window_starts(&old)
        );
        assert_eq!(cut() - first, 1);
        // An edit can leave a chunk id with another text, which is cut again
        assert_ne!(embed::window_starts(&new), embed::window_starts(&old));
        assert_eq!(
            window_starts(Db::Index, 7, &new),
            embed::window_starts(&new)
        );
        assert_eq!(cut() - first, 2);
        // The same id in the other database is another chunk
        assert_eq!(
            window_starts(Db::Personal, 7, &new),
            embed::window_starts(&new)
        );
        assert_eq!(cut() - first, 3);
    }

    #[test]
    fn neighboring_turns_show_their_prose_and_skip_turns_of_only_tool_calls() {
        let body = "# s\n\n## user\n\nwhere is the config\n\n## assistant\n\nI will look.\n\n### thinking\n\nmaybe in etc\n\n### tool: Bash\n\n```\nls /etc\n```\n\n## assistant\n\n### tool: Read\n\n```\ncat brain.toml\n```\n\n## user\n\nthe match\n\n## assistant\n\n### tool: Bash\n\n```\nrg x\n```\n\n## assistant\n\nIt is in brain.toml.\n";
        let turn = |role: &str, text: &str| SessionTurn {
            role: role.into(),
            text: text.into(),
        };
        let (before, after) = neighbor_turns(body, "the match", 2);
        assert_eq!(
            before,
            [
                turn("user", "where is the config"),
                turn("assistant", "I will look.")
            ]
        );
        assert_eq!(after, [turn("assistant", "It is in brain.toml.")]);
    }

    #[test]
    fn neighbor_turns_are_the_turns_around_the_chunk() {
        let body = "# s\n\n## user\n\nfirst\n\n## assistant\n\nsecond\n\n### tool: Bash\n\nls\n\n## user\n\nthird\n";
        let turn = |role: &str, text: &str| SessionTurn {
            role: role.into(),
            text: text.into(),
        };
        let (before, after) = neighbor_turns(body, "second\n\n### tool: Bash", 1);
        assert_eq!(before, [turn("user", "first")]);
        assert_eq!(after, [turn("user", "third")]);

        let (before, after) = neighbor_turns(body, "# s", 1);
        assert_eq!(before, []);
        assert_eq!(after, [turn("user", "first")]);

        let (before, after) = neighbor_turns(body, "third", 5);
        assert_eq!(before, [turn("user", "first"), turn("assistant", "second")]);
        assert_eq!(after, []);

        assert_eq!(neighbor_turns(body, "missing", 1), Turns::default());
    }

    #[test]
    fn a_compaction_summary_is_never_a_neighbor_turn_nor_part_of_one() {
        let body = "# s\n\n## user\n\nfirst\n\n## assistant\n\nsecond\n\n## summary at 2026-11-18T12:00:00Z\n\nthe summary text\n\n## user\n\nthird\n";
        let turn = |role: &str, text: &str| SessionTurn {
            role: role.into(),
            text: text.into(),
        };
        let (before, after) = neighbor_turns(body, "third", 5);
        assert_eq!(before, [turn("user", "first"), turn("assistant", "second")]);
        assert_eq!(after, []);
        let (before, after) = neighbor_turns(body, "first", 5);
        assert_eq!(before, []);
        assert_eq!(after, [turn("assistant", "second"), turn("user", "third")]);
    }
}
