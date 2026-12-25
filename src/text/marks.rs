//! The text formats session archives and handoffs share: the agent names, the collector's update
//! marks, compaction summary headings and the last turns of a transcript

use std::borrow::Cow;
use std::ops::Range;

use crate::text::scan::headings;

pub const CLAUDE: &str = "claude";
pub const CODEX: &str = "codex";
pub const OPENCODE: &str = "opencode";
pub const GROK: &str = "grok";

/// The level 2 heading of a compaction summary, before the record's timestamp or `UNKNOWN_TIME`
pub(crate) const SUMMARY_HEADING: &str = "summary at ";
pub(crate) const UNKNOWN_TIME: &str = "unknown";

/// The time of a compaction summary's heading text, `unknown` when its record had none, and None
/// for any other heading. The time shape keeps a note's own `summary at ...` heading out
pub(crate) fn summary_time(heading: &str) -> Option<&str> {
    let at = heading.trim().strip_prefix(SUMMARY_HEADING)?.trim();
    let dated = at.len() > 5
        && at.as_bytes()[..4].iter().all(u8::is_ascii_digit)
        && at.as_bytes()[4] == b'-';
    (dated || at == UNKNOWN_TIME).then_some(at)
}

/// The compaction summary sections of a transcript, each from its heading to the next turn, tool
/// call or thinking heading, the headings `render_turns` writes
pub(crate) fn summary_ranges(body: &str) -> Vec<Range<usize>> {
    ranges_of(body, |heading| summary_time(heading).is_some())
}

/// The turn, tool and thinking sections of a transcript whose heading `pick` takes
fn ranges_of(body: &str, pick: impl Fn(&str) -> bool) -> Vec<Range<usize>> {
    let turns: Vec<_> = headings(body)
        .into_iter()
        .filter(|heading| {
            let text = heading.text.trim();
            match heading.level {
                2 => matches!(text, "user" | "assistant") || summary_time(text).is_some(),
                3 => {
                    text == "thinking"
                        || text.starts_with("tool:")
                        || text.starts_with("tool error:")
                }
                _ => false,
            }
        })
        .collect();
    turns
        .iter()
        .enumerate()
        .filter(|(_, heading)| pick(heading.text.trim()))
        .map(|(at, heading)| {
            let end = turns.get(at + 1).map_or(body.len(), |next| next.offset);
            heading.offset..end
        })
        .collect()
}

/// A transcript without its compaction summaries, which search, the index and distillation never read
pub(crate) fn without_summaries(body: &str) -> Cow<'_, str> {
    without(body, summary_ranges(body))
}

/// A transcript without its `session_review` calls, so distillation never reads an opinion as a fact
pub(crate) fn without_reviews(body: &str) -> Cow<'_, str> {
    let ranges = ranges_of(body, |heading| {
        heading
            .strip_prefix("tool:")
            .or_else(|| heading.strip_prefix("tool error:"))
            .is_some_and(|tool| tool.trim().ends_with(REVIEW_TOOL))
    });
    without(body, ranges)
}

fn without(body: &str, ranges: Vec<Range<usize>>) -> Cow<'_, str> {
    if ranges.is_empty() {
        return Cow::Borrowed(body);
    }
    let mut out = String::with_capacity(body.len());
    let mut from = 0;
    for range in ranges {
        out.push_str(&body[from..range.start]);
        from = range.end;
    }
    out.push_str(&body[from..]);
    Cow::Owned(out)
}

/// The type of a session review. A plain `review` would also catch a note about a book
pub const REVIEW_TYPE: &str = "session-review";
/// The MCP tool that writes one. Agents list it under a prefix, such as `mcp__brain__`
pub const REVIEW_TOOL: &str = "session_review";

/// The first line of a handoff taken from a compaction summary, which says no agent wrote it
pub const HEADING: &str = "# Handoff from a compacted session";
/// The start of the last line of such a handoff
pub const NEWER: &str = "Turns after this summary are newer: see Recent sessions, or get";
/// The agent a handoff taken from a summary names, which the distiller weighs as an agent's
pub const AGENT: &str = "compaction";

pub(crate) const MARK_OPEN: &str = "<!-- brain-updated: ";
pub(crate) const MARK_CLOSE: &str = " -->";

/// `YYYY-MM-DDTHH:MM:SS`, then only the bytes a fraction or a zone uses
fn iso_shaped(ts: &str) -> bool {
    let bytes = ts.as_bytes();
    bytes.len() >= 19
        && bytes[..19].iter().enumerate().all(|(at, byte)| match at {
            4 | 7 => *byte == b'-',
            10 => *byte == b'T',
            13 | 16 => *byte == b':',
            _ => byte.is_ascii_digit(),
        })
        && bytes[19..]
            .iter()
            .all(|byte| byte.is_ascii_digit() || b".:+-Z".contains(byte))
}

fn mark_time(line: &str) -> Option<&str> {
    line.trim_end_matches(['\n', '\r'])
        .strip_prefix(MARK_OPEN)?
        .strip_suffix(MARK_CLOSE)
        .map(str::trim)
        .filter(|ts| iso_shaped(ts))
}

/// A mark where the collector writes one: after a blank line, and before the end or the next turn
fn written_mark(text: &str, start: usize, end: usize) -> bool {
    mark_time(&text[start..end]).is_some()
        && text[..start].ends_with("\n\n")
        && (text[end..].trim().is_empty() || text[end..].starts_with("\n##"))
}

/// The time the last line marks, which a full parse and `index_tail` both weigh against the frontmatter
pub(crate) fn marked_updated(text: &str) -> Option<String> {
    let last = text.trim_end();
    let start = last.rfind('\n').map_or(0, |at| at + 1);
    if !written_mark(text, start, last.len()) {
        return None;
    }

    mark_time(&last[start..]).map(str::to_string)
}

/// A session text without its update marks, and where each cut sits, to map an offset back to the file
pub(crate) struct Unmarked<'a> {
    pub text: Cow<'a, str>,
    /// The offset in `text` of each cut, and the bytes removed up to and through it
    cuts: Vec<(usize, usize)>,
}

impl<'a> Unmarked<'a> {
    /// `text` as it is, with no cut
    pub(crate) fn whole(text: &'a str) -> Self {
        Self {
            text: Cow::Borrowed(text),
            cuts: Vec::new(),
        }
    }

    /// The offset in the file of an offset in the text
    pub(crate) fn file_offset(&self, at: usize) -> usize {
        let removed = self
            .cuts
            .iter()
            .take_while(|(cut, _)| *cut <= at)
            .last()
            .map_or(0, |(_, removed)| *removed);
        at + removed
    }
}

/// Drops each collector mark with the blank line `updated_mark` puts before it, so the text is what an archive without marks holds
pub(crate) fn strip_marks(text: &str) -> Unmarked<'_> {
    if !text.contains(MARK_OPEN) {
        return Unmarked {
            text: Cow::Borrowed(text),
            cuts: Vec::new(),
        };
    }

    let mut out = String::with_capacity(text.len());
    let (mut cuts, mut removed, mut copied, mut at) = (Vec::new(), 0, 0, 0);
    for line in text.split_inclusive('\n') {
        let start = at;
        at += line.len();
        // A mark quoted in a turn or inside a fence stays, as the turn's own text
        if start == 0 || !written_mark(text, start, at) {
            continue;
        }

        let from = (start - 1).max(copied);
        out.push_str(&text[copied..from]);
        removed += at - from;
        cuts.push((out.len(), removed));
        copied = at;
    }
    out.push_str(&text[copied..]);
    Unmarked {
        text: Cow::Owned(out),
        cuts,
    }
}

/// What a session said last. With a summary, only the turns after the latest one, since it is true up to its time
#[derive(Default)]
pub(crate) struct LastTurns<'a> {
    pub(crate) summary: Option<(Option<&'a str>, &'a str)>,
    pub(crate) user: Option<&'a str>,
    pub(crate) reply: Option<&'a str>,
}

enum Role<'a> {
    User,
    Assistant,
    Summary(Option<&'a str>),
}

fn role(heading: &str) -> Option<Role<'_>> {
    let heading = heading.trim();
    match heading {
        "user" => Some(Role::User),
        "assistant" => Some(Role::Assistant),
        _ => summary_time(heading).map(|at| Role::Summary(Some(at))),
    }
}

/// The turns of a session body as `session::render_turns` writes them, read from the end
pub(crate) fn last_turns(body: &str) -> LastTurns<'_> {
    let found = headings(body);
    let marks: Vec<(usize, Role<'_>)> = found
        .iter()
        .filter(|heading| heading.level == 2)
        .filter_map(|heading| {
            let line = &body[heading.offset..];
            let line = line.split_once('\n').map_or(line, |(line, _)| line);
            let text = line.trim_start().trim_start_matches('#');
            role(text).map(|role| (heading.offset, role))
        })
        .collect();
    let section = |at: usize| {
        let start = marks[at].0;
        let end = marks.get(at + 1).map_or(body.len(), |next| next.0);
        let text = &body[start..end];
        prose(text.split_once('\n').map_or("", |(_, rest)| rest)).trim()
    };
    let mut out = LastTurns::default();
    let latest = marks
        .iter()
        .rposition(|(_, role)| matches!(role, Role::Summary(_)));
    if let Some(at) = latest
        && let Role::Summary(stamp) = marks[at].1
    {
        let text = section(at);
        if !text.is_empty() {
            out.summary = Some((stamp, text));
        }
    }

    let after = latest.map_or(0, |at| at + 1);
    for at in (after..marks.len()).rev() {
        if out.user.is_some() && out.reply.is_some() {
            break;
        }

        let slot = match marks[at].1 {
            Role::User => &mut out.user,
            Role::Assistant => &mut out.reply,
            Role::Summary(_) => continue,
        };
        if slot.is_none() {
            let text = section(at);
            if !text.is_empty() {
                *slot = Some(text);
            }
        }
    }
    out
}

/// A turn's text before its first tool call or thinking section
fn prose(text: &str) -> &str {
    headings(text)
        .into_iter()
        .find(|heading| {
            heading.level == 3
                && (heading.text == "thinking"
                    || heading.text.starts_with("tool:")
                    || heading.text.starts_with("tool error:"))
        })
        .map_or(text, |heading| &text[..heading.offset])
}

/// `text` on one line of at most `cap` characters, cut at a word and marked with `…`. A cut at a
/// sentence, as `cut_note` makes, can drop most of a line that has one early full stop
pub(crate) fn one_line(text: &str, cap: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= cap {
        return flat;
    }
    let end = flat
        .char_indices()
        .nth(cap.saturating_sub(1))
        .map_or(flat.len(), |(at, _)| at);
    let head = &flat[..end];
    let kept = head
        .rfind(' ')
        .filter(|at| *at > head.len() / 2)
        .map_or(head, |at| &head[..at]);
    format!("{}…", kept.trim_end_matches([',', ';', ':', ' ']))
}

/// `body` whole when it has at most `cap` characters, else its paragraphs that fit, else the
/// sentences or lines of its first paragraph that fit
pub(crate) fn cut_note(body: &str, cap: usize) -> &str {
    let Some((limit, _)) = body.char_indices().nth(cap) else {
        return body;
    };
    let mut offset = 0;
    let mut paragraphs = "";
    for line in body.split_inclusive('\n') {
        if line.trim().is_empty() {
            let head = body[..offset].trim_end();
            if head.len() > limit {
                break;
            }
            paragraphs = head;
        }
        offset += line.len();
    }
    if !paragraphs.is_empty() {
        return paragraphs;
    }
    let mut end = 0;
    let mut space = 0;
    let mut chars = body[..limit].char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        let next = chars
            .peek()
            .map(|(_, next)| *next)
            .or_else(|| body[limit..].chars().next());
        if ch == '\n' {
            end = at;
        } else if matches!(ch, '.' | '!' | '?') && next.is_some_and(char::is_whitespace) {
            end = at + ch.len_utf8();
        } else if ch.is_whitespace() {
            space = at;
        }
    }
    if body[limit..].starts_with('\n') {
        end = limit;
    }
    let kept = match (end, space) {
        (0, 0) => &body[..limit],
        (0, space) => &body[..space],
        (end, _) => &body[..end],
    };
    kept.trim_end()
}
