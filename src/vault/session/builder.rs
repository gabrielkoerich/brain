use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use super::{Builder, Session, Turn};

/// Prefilter caps, in characters. Tool output is the bulk of a session and the least useful part
const TOOL_INPUT_MAX: usize = 800;

const TOOL_OUTPUT_MAX: usize = 1_600;

const TEXT_MAX: usize = 6_000;

const THINKING_MAX: usize = 1_500;

/// Below this, dedup would eat real answers like "Done" and saves nothing worth having
const DEDUP_MIN: usize = 200;

const TITLE_MAX: usize = 120;

/// Collects turns with the prefilter applied, so a parser only reports what it read
/// How a tool call ended
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Ok,
    Failed,
}

/// What a parser learns about the session beside its turns. `None` leaves a field as it is
#[derive(Default)]
pub(crate) struct Meta {
    pub(crate) cwd: Option<String>,
    pub(crate) project: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) branch: Option<String>,
    pub(crate) parent: Option<String>,
}

impl Builder {
    pub(crate) fn new(agent: &str, id: &str) -> Self {
        Self {
            session: Session {
                agent: agent.to_string(),
                id: id.to_string(),
                ..Session::default()
            },
            seen: HashSet::new(),
            calls: HashMap::new(),
            pending: HashSet::new(),
        }
    }

    /// True when no tool call waits for its output
    pub(crate) fn quiet(&self) -> bool {
        self.pending.is_empty()
    }

    /// Keeps the first value each field gets
    pub(crate) fn describe(&mut self, meta: Meta) {
        let session = &mut self.session;
        let parent = meta.parent.filter(|parent| *parent != session.id);
        for (slot, value) in [
            (&mut session.parent, parent),
            (&mut session.cwd, meta.cwd),
            (&mut session.project, meta.project),
            (&mut session.model, meta.model),
            (&mut session.branch, meta.branch),
        ] {
            if slot.is_none() {
                *slot = value;
            }
        }
    }

    /// The turn count and last timestamp so far, where a cut between pushes can fall
    pub(crate) fn progress(&self) -> (usize, Option<String>) {
        (self.session.turns.len(), self.session.updated.clone())
    }

    pub(crate) fn record(&mut self) {
        self.session.counts.records += 1;
    }

    pub(crate) fn unknown(&mut self) {
        self.session.counts.unknown += 1;
    }

    pub(crate) fn dropped(&mut self) {
        self.session.counts.dropped += 1;
    }

    pub(crate) fn user(&mut self, text: &str) {
        // A user turn ends the agent's turn, so a call with no output by then never gets one
        if !text.trim().is_empty() {
            self.pending.clear();
        }
        self.text(text, TEXT_MAX, Turn::User);
    }

    pub(crate) fn assistant(&mut self, text: &str) {
        self.text(text, TEXT_MAX, Turn::Assistant);
    }

    pub(crate) fn thinking(&mut self, text: &str) {
        self.text(text, THINKING_MAX, Turn::Thinking);
    }

    /// A compaction summary, stamped with the record's time. It starts like boilerplate, so it skips that check
    pub(crate) fn summary(&mut self, text: &str, at: Option<&str>) {
        // Counted as dropped, as before summaries were kept, so the header reads as it did
        self.dropped();
        let text = clean(text);
        if text.is_empty() {
            return;
        }

        let (text, _) = clip(&text, TEXT_MAX);
        let at = at
            .map(str::trim)
            .filter(|at| !at.is_empty())
            .map(str::to_string);
        self.session.turns.push(Turn::Summary { at, text });
    }

    fn text(&mut self, text: &str, max: usize, wrap: impl FnOnce(String) -> Turn) {
        let text = clean(text);
        if text.is_empty() || is_boilerplate(&text) {
            self.dropped();
            return;
        }

        let (text, clipped) = clip(&text, max);
        if text.len() >= DEDUP_MIN && !self.seen.insert(text.clone()) {
            self.dropped();
            return;
        }

        self.session.counts.truncated += usize::from(clipped);
        self.session.turns.push(wrap(text));
    }

    pub(crate) fn tool(&mut self, name: &str, input: &str, output: &str, outcome: Outcome) {
        let (output, clipped) = clip(output.trim(), TOOL_OUTPUT_MAX);
        self.session.counts.truncated += usize::from(clipped);
        self.push_call(name, input);
        if let Some(Turn::Tool {
            output: slot,
            error: failed,
            ..
        }) = self.session.turns.last_mut()
        {
            *slot = output;
            *failed = outcome == Outcome::Failed;
        }
    }

    /// Claude and Codex report a call and its output as separate records, often far apart, so the
    /// call id ties the output back to the turn the call created
    pub(crate) fn tool_call(&mut self, call_id: &str, name: &str, input: &str) {
        self.calls
            .insert(call_id.to_string(), self.session.turns.len());
        if !call_id.is_empty() {
            self.pending.insert(call_id.to_string());
        }
        self.push_call(name, input);
    }

    pub(crate) fn tool_output(&mut self, call_id: &str, output: &str, outcome: Outcome) {
        self.pending.remove(call_id);
        let (output, clipped) = clip(output.trim(), TOOL_OUTPUT_MAX);
        self.session.counts.truncated += usize::from(clipped);
        let turn = self
            .calls
            .get(call_id)
            .copied()
            .and_then(|at| self.session.turns.get_mut(at));
        match turn {
            Some(Turn::Tool {
                output: slot,
                error: failed,
                ..
            }) => {
                *slot = output;
                *failed = outcome == Outcome::Failed;
            }
            _ => self.session.turns.push(Turn::Tool {
                name: "result".to_string(),
                input: String::new(),
                output,
                error: outcome == Outcome::Failed,
            }),
        }
    }

    fn push_call(&mut self, name: &str, input: &str) {
        let (input, clipped) = clip(input.trim(), TOOL_INPUT_MAX);
        self.session.counts.truncated += usize::from(clipped);
        self.session.turns.push(Turn::Tool {
            name: if name.is_empty() { "tool" } else { name }.to_string(),
            input,
            output: String::new(),
            error: false,
        });
    }

    /// Records the span of the session from the records that carry a timestamp
    pub(crate) fn stamp(&mut self, ts: Option<&str>) {
        let Some(ts) = ts.map(str::trim).filter(|ts| !ts.is_empty()) else {
            return;
        };
        if self.session.started.is_none() {
            self.session.started = Some(ts.to_string());
        }
        self.session.updated = Some(ts.to_string());
    }

    /// Keeps the first non-empty, trimmed to one line
    pub(crate) fn title(&mut self, title: &str) {
        if self.session.title.is_some() {
            return;
        }

        let line = title.trim().lines().next().unwrap_or("").trim();
        if !line.is_empty() {
            self.session.title = Some(clip_head(line, TITLE_MAX));
        }
    }

    /// `None` when nothing survived the prefilter, so the caller counts the session as ignored
    pub(crate) fn finish(self) -> Option<Session> {
        let mut session = self.session;
        if session.turns.is_empty() {
            return None;
        }

        if session.title.is_none() {
            session.title = first_user_line(&session.turns);
        }
        Some(session)
    }
}

fn first_user_line(turns: &[Turn]) -> Option<String> {
    let first = turns.iter().find_map(|turn| match turn {
        Turn::User(text) => Some(text.as_str()),
        _ => None,
    })?;
    let line = first
        .lines()
        .map(|line| line.trim().trim_start_matches('#').trim())
        .find(|line| !line.is_empty())?;
    Some(clip_head(line, TITLE_MAX))
}

static REMINDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<system-reminder>.*?</system-reminder>").expect("reminder regex")
});

/// An agent system prompt, which repeats across thousands of sessions and carries no learning
static AGENT_PROMPT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^you are (?:a|an|the) [\w -]{0,40}agent\b").expect("agent prompt regex")
});

/// Harness scaffolding that is regenerated on every session, so it teaches the distiller nothing
const BOILERPLATE: &[&str] = &[
    "<environment_context>",
    "<permissions instructions>",
    "<user_instructions>",
    "<command-name>",
    "<command-message>",
    "<local-command-stdout>",
    "<local-command-stderr>",
    "# AGENTS.md instructions for",
    "# CLAUDE.md instructions for",
    "Caveat: The messages below were generated",
    "This session is being continued from a previous conversation",
];

fn clean(text: &str) -> String {
    REMINDER.replace_all(text, "").trim().to_string()
}

fn is_boilerplate(text: &str) -> bool {
    BOILERPLATE.iter().any(|marker| text.starts_with(marker))
        || (text.len() > 400 && AGENT_PROMPT.is_match(text))
}

/// Clips the middle out, because the head says what ran and the tail says how it ended
fn clip(text: &str, max: usize) -> (String, bool) {
    let total = text.chars().count();
    if total <= max {
        return (text.to_string(), false);
    }

    let head_len = max * 3 / 4;
    let tail_len = max - head_len;
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text.chars().skip(total - tail_len).collect();
    let cut = total - head_len - tail_len;
    (format!("{head}\n… {cut} chars dropped …\n{tail}"), true)
}

fn clip_head(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    format!("{}…", text.chars().take(max).collect::<String>())
}

#[cfg(test)]
mod tests {

    use super::{DEDUP_MIN, clip};
    use crate::text::marks::{CLAUDE, CODEX};
    use crate::vault::session::{Builder, Turn};

    #[test]
    fn clip_keeps_the_head_and_the_tail() {
        let (short, clipped) = clip("abc", 10);
        assert_eq!(short, "abc");
        assert!(!clipped);

        let text = format!("{}{}", "a".repeat(50), "z".repeat(50));
        let (out, clipped) = clip(&text, 20);
        assert!(clipped);
        assert!(out.starts_with(&format!("{}\n", "a".repeat(15))), "{out}");
        assert!(out.ends_with(&format!("\n{}", "z".repeat(5))), "{out}");
        assert!(out.contains("80 chars dropped"), "{out}");
    }

    #[test]
    fn clip_counts_characters_not_bytes() {
        let text = "é".repeat(100);
        let (out, clipped) = clip(&text, 10);
        assert!(clipped);
        assert!(out.starts_with(&"é".repeat(7)), "{out}");
        assert!(out.contains("90 chars dropped"), "{out}");
    }

    #[test]
    fn drops_reminders_boilerplate_and_repeats() {
        let mut builder = Builder::new(CLAUDE, "s1");
        builder.user("real question\n<system-reminder>ignore me</system-reminder>");
        builder.user("<environment_context>\n  <cwd>/x</cwd>\n</environment_context>");
        builder.user(&format!(
            "You are a code review agent.\n\n{}",
            "rules ".repeat(100)
        ));
        let long = "x".repeat(DEDUP_MIN + 10);
        builder.assistant(&long);
        builder.assistant(&long);
        builder.assistant("ok");
        builder.assistant("ok");

        let session = builder.finish().unwrap();
        assert_eq!(
            session.turns,
            vec![
                Turn::User("real question".to_string()),
                Turn::Assistant(long),
                Turn::Assistant("ok".to_string()),
                Turn::Assistant("ok".to_string()),
            ]
        );
        assert_eq!(session.counts.dropped, 3);
        assert_eq!(session.title.as_deref(), Some("real question"));
    }

    #[test]
    fn a_session_with_no_turns_is_none() {
        let mut builder = Builder::new(CODEX, "s2");
        builder.record();
        builder.user("<command-name>/clear</command-name>");
        assert!(builder.finish().is_none());
    }
}
