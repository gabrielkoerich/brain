//! Training data for a fine-tune: agent sessions and notes as chat JSONL, without personal or finance rows

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::Serialize;

use crate::config::{Config, SESSIONS, Scope, Source};
use crate::store::index::row_scope;
use crate::text::fsio::atomic_write;
use crate::text::marks::{strip_marks, without_summaries};
use crate::text::redact::redact;
use crate::text::scan::{Heading, headings};
use crate::upkeep::ingest::walk_files;
use crate::{ParsedDoc, parse, parse_session};

/// A tool call's input or output past this many bytes is clipped, so one log does not fill a window
const TOOL_BYTES: usize = 1500;
/// The least of a reply a window keeps when the turns before it filled the budget
const MIN_REPLY_BYTES: usize = 256;

pub struct Options {
    pub out: PathBuf,
    /// The newest docs that go to valid.jsonl, in percent
    pub valid_percent: usize,
    /// An example's text stays under this many bytes. A longer session is split into windows
    pub max_bytes: usize,
    /// Projects left out whole, such as one whose sessions read personal notes
    pub skip_projects: Vec<String>,
}

#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub struct Report {
    pub train: usize,
    pub valid: usize,
    pub sessions: usize,
    pub notes: usize,
    pub skipped_private: usize,
    pub skipped_stream: usize,
    pub skipped_daily: usize,
    pub skipped_inactive: usize,
    pub skipped_project: usize,
    pub redacted: usize,
}

#[derive(Serialize)]
struct Message {
    role: &'static str,
    content: String,
}

#[derive(Serialize)]
struct Example {
    messages: Vec<Message>,
}

/// One doc's examples, which all go to the same split so a session never trains and validates at once
struct Doc {
    key: (String, String),
    examples: Vec<Example>,
}

/**
 * Writes `train.jsonl` and `valid.jsonl` under `opts.out` in the chat format `mlx_lm.lora` reads.
 * It reads the files, never the index, so it runs beside a server. A row's scope is the one the
 * index would give it, and personal and finance rows never leave. Streams of configured
 * `session_agents` and daily notes are left out, since they are not coding work
 **/
pub fn export(config: &Config, opts: &Options) -> Result<Report> {
    let mut report = Report::default();
    let mut docs = Vec::new();
    for source in config.indexed_sources() {
        for file in walk_files(&source, &config.vault)? {
            if let Some(doc) = read_doc(config, &source, &file, opts, &mut report)? {
                docs.push(doc);
            }
        }
    }

    docs.sort_by(|a, b| a.key.cmp(&b.key));
    let valid_docs = if docs.len() < 2 {
        0
    } else {
        (docs.len() * opts.valid_percent).div_ceil(100).max(1)
    };
    let cut = docs.len() - valid_docs;
    let mut train = String::new();
    let mut valid = String::new();
    for (at, doc) in docs.iter().enumerate() {
        let (out, count) = if at < cut {
            (&mut train, &mut report.train)
        } else {
            (&mut valid, &mut report.valid)
        };
        for example in &doc.examples {
            out.push_str(&serde_json::to_string(example).context("encode an example")?);
            out.push('\n');
            *count += 1;
        }
    }

    atomic_write(&opts.out.join("train.jsonl"), train.as_bytes())?;
    atomic_write(&opts.out.join("valid.jsonl"), valid.as_bytes())?;
    Ok(report)
}

fn read_doc(
    config: &Config,
    source: &Source,
    file: &Path,
    opts: &Options,
    report: &mut Report,
) -> Result<Option<Doc>> {
    let session = source.name == SESSIONS;
    let rel = source.rel(file);
    if session && is_stream(config, &rel) {
        report.skipped_stream += 1;
        return Ok(None);
    }

    if !session && is_daily(config, source, &rel) {
        report.skipped_daily += 1;
        return Ok(None);
    }

    let text = fs::read_to_string(file).with_context(|| format!("read {}", file.display()))?;
    let parsed = if session {
        parse_session(file, &text)
    } else {
        parse(file, &text)
    };
    if matches!(
        row_scope(source, file, parsed.scope.as_deref()),
        Scope::Personal | Scope::Finance
    ) {
        report.skipped_private += 1;
        return Ok(None);
    }

    if matches!(parsed.status.as_deref(), Some("superseded" | "archived")) {
        report.skipped_inactive += 1;
        return Ok(None);
    }

    if parsed
        .project
        .as_ref()
        .is_some_and(|project| opts.skip_projects.contains(project))
    {
        report.skipped_project += 1;
        return Ok(None);
    }

    let examples = if session {
        session_examples(&parsed, opts.max_bytes)
    } else {
        note_examples(&parsed, opts.max_bytes)
    };
    if examples.is_empty() {
        return Ok(None);
    }

    if session {
        report.sessions += 1;
    } else {
        report.notes += 1;
    }

    let examples = examples
        .into_iter()
        .map(|mut example| {
            for message in &mut example.messages {
                let clean = redact(&message.content);
                report.redacted += clean.rules.len();
                message.content = clean.text;
            }
            example
        })
        .collect();
    let date = parsed
        .created
        .clone()
        .or_else(|| parsed.updated.clone())
        .unwrap_or_default();
    Ok(Some(Doc {
        key: (date, format!("{}/{rel}", source.name)),
        examples,
    }))
}

/// A configured agent's folder under `raw/` holds a program's stream, not an agent session
fn is_stream(config: &Config, rel: &str) -> bool {
    rel.split('/')
        .next()
        .is_some_and(|agent| config.session_agent(agent).is_some())
}

/// `[daily] folder` is `<source>/<folder>`, and the notes directly inside it are the daily notes
fn is_daily(config: &Config, source: &Source, rel: &str) -> bool {
    let Some(folder) = config
        .daily
        .folder
        .strip_prefix(&source.name)
        .and_then(|rest| rest.strip_prefix('/'))
    else {
        return false;
    };
    rel.strip_prefix(folder)
        .and_then(|rest| rest.strip_prefix('/'))
        .is_some_and(|name| !name.contains('/'))
}

fn system(project: Option<&str>) -> Message {
    let content = match project {
        Some(project) => format!("You are a coding agent working in the {project} project."),
        None => "You are a coding agent.".to_string(),
    };
    Message {
        role: "system",
        content,
    }
}

fn note_examples(parsed: &ParsedDoc, max_bytes: usize) -> Vec<Example> {
    let body = strip_marks(&parsed.body).text.trim().to_string();
    if body.is_empty() {
        return Vec::new();
    }

    let question = match parsed.project.as_deref() {
        Some(project) => format!("What do you know about \"{}\" in {project}?", parsed.title),
        None => format!("What do you know about \"{}\"?", parsed.title),
    };
    vec![Example {
        messages: vec![
            system(parsed.project.as_deref()),
            Message {
                role: "user",
                content: question,
            },
            Message {
                role: "assistant",
                content: clip(&body, max_bytes).to_string(),
            },
        ],
    }]
}

/// The session's turns, cut into windows that each open on a user turn and close on an assistant one
fn session_examples(parsed: &ParsedDoc, max_bytes: usize) -> Vec<Example> {
    let body = without_summaries(&parsed.body);
    let body = strip_marks(&body).text.into_owned();
    let turns = turns(&body, max_bytes);
    let mut examples = Vec::new();
    let mut window: Vec<Message> = Vec::new();
    let mut size = 0;
    for mut turn in turns {
        if turn.role == "user" && size + turn.content.len() > max_bytes {
            push_window(&mut examples, &mut window, parsed.project.as_deref());
            size = 0;
        }

        if window.is_empty() && turn.role != "user" {
            continue;
        }

        if turn.role == "assistant" {
            // A reply fits what is left of the window, so an example stays near max_bytes
            let budget = max_bytes.saturating_sub(size).max(MIN_REPLY_BYTES);
            turn.content.truncate(clip(&turn.content, budget).len());
        }

        size += turn.content.len();
        window.push(turn);
    }

    push_window(&mut examples, &mut window, parsed.project.as_deref());
    examples
}

fn push_window(examples: &mut Vec<Example>, window: &mut Vec<Message>, project: Option<&str>) {
    while window.last().is_some_and(|last| last.role != "assistant") {
        window.pop();
    }

    if window.is_empty() {
        return;
    }

    let mut messages = vec![system(project)];
    messages.append(window);
    examples.push(Example { messages });
}

/// The `## user` and `## assistant` turns, with a speaker's consecutive turns joined into one
fn turns(body: &str, max_bytes: usize) -> Vec<Message> {
    let marks: Vec<Heading> = headings(body)
        .into_iter()
        .filter(|h| h.level == 2 && (h.text == "user" || h.text == "assistant"))
        .collect();
    let mut out: Vec<Message> = Vec::new();
    for (at, heading) in marks.iter().enumerate() {
        let start = body[heading.offset..]
            .find('\n')
            .map_or(body.len(), |nl| heading.offset + nl + 1);
        let end = marks.get(at + 1).map_or(body.len(), |next| next.offset);
        let role = if heading.text == "user" {
            "user"
        } else {
            "assistant"
        };
        let text = turn_text(&body[start..end]);
        if text.is_empty() {
            continue;
        }

        match out.last_mut() {
            Some(last) if last.role == role => {
                last.content.push_str("\n\n");
                last.content.push_str(&text);
            }
            _ => out.push(Message {
                role,
                content: text,
            }),
        }
    }
    for message in &mut out {
        message
            .content
            .truncate(clip(&message.content, max_bytes).len());
    }
    out
}

/// A turn without its thinking, and with each tool call clipped. Some agents put thinking in a user turn
fn turn_text(turn: &str) -> String {
    let nested: Vec<Heading> = headings(turn)
        .into_iter()
        .filter(|h| {
            h.level == 3
                && (h.text == "thinking"
                    || h.text.starts_with("tool:")
                    || h.text.starts_with("tool error:"))
        })
        .collect();
    let mut out = turn[..nested.first().map_or(turn.len(), |h| h.offset)]
        .trim()
        .to_string();
    for (at, heading) in nested.iter().enumerate() {
        if heading.text == "thinking" {
            continue;
        }

        let end = nested.get(at + 1).map_or(turn.len(), |next| next.offset);
        let section = turn[heading.offset..end].trim();
        if !out.is_empty() {
            out.push_str("\n\n");
        }

        out.push_str(clip(section, TOOL_BYTES * 2));
        if section.len() > TOOL_BYTES * 2 {
            out.push_str("\n[clipped]");
        }
    }
    out
}

/// The longest prefix of `text` within `max` bytes that ends on a char boundary
fn clip(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }

    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests;
