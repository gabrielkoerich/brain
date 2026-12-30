//! Training data for a fine-tune: agent sessions and notes as chat JSONL, without personal or finance rows

use std::path::{Path, PathBuf};
use std::{fs, mem};

use anyhow::{Context as _, Result};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::config::{Config, SESSIONS, Scope, Source};
use crate::store::index::row_scope;
use crate::text::fsio::atomic_write;
use crate::text::marks::{REVIEW_TYPE, strip_marks, without_summaries};
use crate::text::redact::redact;
use crate::text::scan::{Heading, headings};
use crate::upkeep::ingest::walk_files;
use crate::vault::daily;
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
    pub skipped_review: usize,
    pub skipped_project: usize,
    pub redacted: usize,
}

#[derive(Serialize)]
struct Message {
    role: &'static str,
    content: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<ToolCall>,
}

/// A call in the chat format's `tool_calls`, which Qwen's template renders as the model's own tool call
#[derive(Serialize, Clone)]
struct ToolCall {
    #[serde(rename = "type")]
    kind: &'static str,
    function: Call,
}

#[derive(Serialize, Clone)]
struct Call {
    name: String,
    arguments: Value,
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

    if parsed.doc_type.as_deref() == Some(REVIEW_TYPE) {
        report.skipped_review += 1;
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
                for call in &mut message.tool_calls {
                    redact_arguments(&mut call.function.arguments, &mut report.redacted);
                }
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

/// The notes directly inside the daily folder and the extra folders are the daily notes
fn is_daily(config: &Config, source: &Source, rel: &str) -> bool {
    let path = format!("{}/{rel}", source.name);
    path.rsplit_once('/')
        .is_some_and(|(dir, _)| daily::calendar_folders(config).contains(&dir))
}

impl Message {
    fn new(role: &'static str, content: String) -> Self {
        Self {
            role,
            content,
            tool_calls: Vec::new(),
        }
    }

    /// The bytes the message adds to a window, its tool call arguments included
    fn size(&self) -> usize {
        self.content.len()
            + self
                .tool_calls
                .iter()
                .map(|call| call.function.name.len() + call.function.arguments.to_string().len())
                .sum::<usize>()
    }
}

fn system(project: Option<&str>) -> Message {
    let content = match project {
        Some(project) => format!("You are a coding agent working in the {project} project."),
        None => "You are a coding agent.".to_string(),
    };
    Message::new("system", content)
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
            Message::new("user", question),
            Message::new("assistant", clip(&body, max_bytes).to_string()),
        ],
    }]
}

/**
 * The session's messages, cut into windows that each open on a user turn and close on an assistant
 * message. A task whose tool calls outrun one window goes on in the next, which opens on the same
 * user turn so every example starts from the request
 **/
fn session_examples(parsed: &ParsedDoc, max_bytes: usize) -> Vec<Example> {
    let body = without_summaries(&parsed.body);
    let body = strip_marks(&body).text.into_owned();
    let project = parsed.project.as_deref();
    let mut examples = Vec::new();
    let mut window: Vec<Message> = Vec::new();
    let mut request: Option<Message> = None;
    let mut size = 0;
    for mut message in messages(&body) {
        if message.role == "user" {
            message
                .content
                .truncate(clip(&message.content, max_bytes / 2).len());
            if size + message.size() > max_bytes {
                push_window(&mut examples, &mut window, project);
                size = 0;
            }

            request = Some(Message::new("user", message.content.clone()));
            size += message.size();
            window.push(message);
            continue;
        }

        let Some(asked) = &request else {
            continue;
        };

        // A tool output stays with its call, so a window only splits before an assistant message
        if message.role == "assistant" && size + message.size() > max_bytes && window.len() > 1 {
            push_window(&mut examples, &mut window, project);
            let asked = Message::new("user", asked.content.clone());
            size = asked.size();
            window.push(asked);
        }

        // A reply fits what is left of the window, so an example stays near max_bytes
        let budget = max_bytes.saturating_sub(size).max(MIN_REPLY_BYTES);
        message
            .content
            .truncate(clip(&message.content, budget).len());
        size += message.size();
        window.push(message);
    }

    push_window(&mut examples, &mut window, project);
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

/**
 * The `## user` and `## assistant` turns as chat messages. Thinking is dropped. Each tool call
 * becomes an assistant message with `tool_calls`, carrying the prose before it, and a `tool` message
 * with its output. A speaker's consecutive text is joined into one message
 **/
fn messages(body: &str) -> Vec<Message> {
    let marks: Vec<Heading> = headings(body)
        .into_iter()
        .filter(|h| h.level == 2 && (h.text == "user" || h.text == "assistant"))
        .collect();
    let mut out: Vec<Message> = Vec::new();
    let mut prose = String::new();
    for (at, heading) in marks.iter().enumerate() {
        let start = body[heading.offset..]
            .find('\n')
            .map_or(body.len(), |nl| heading.offset + nl + 1);
        let end = marks.get(at + 1).map_or(body.len(), |next| next.offset);
        let (text, calls) = split_turn(&body[start..end]);
        if heading.text == "user" {
            flush_prose(&mut out, &mut prose);
            if text.is_empty() {
                continue;
            }

            match out.last_mut() {
                Some(last) if last.role == "user" => {
                    last.content.push_str("\n\n");
                    last.content.push_str(&text);
                }
                _ => out.push(Message::new("user", text)),
            }
            continue;
        }

        join(&mut prose, &text);
        for (call, output) in calls {
            out.push(Message {
                role: "assistant",
                content: mem::take(&mut prose),
                tool_calls: vec![call],
            });
            out.push(Message::new("tool", output));
        }
    }

    flush_prose(&mut out, &mut prose);
    out
}

fn join(prose: &mut String, text: &str) {
    if text.is_empty() {
        return;
    }

    if !prose.is_empty() {
        prose.push_str("\n\n");
    }

    prose.push_str(text);
}

fn flush_prose(out: &mut Vec<Message>, prose: &mut String) {
    if !prose.is_empty() {
        out.push(Message::new("assistant", mem::take(prose)));
    }
}

/// A turn's own text before its first nested section, and its tool calls with their clipped output
fn split_turn(turn: &str) -> (String, Vec<(ToolCall, String)>) {
    let nested: Vec<Heading> = headings(turn)
        .into_iter()
        .filter(|h| {
            h.level == 3
                && (h.text == "thinking"
                    || h.text.starts_with("tool:")
                    || h.text.starts_with("tool error:"))
        })
        .collect();
    let text = turn[..nested.first().map_or(turn.len(), |h| h.offset)]
        .trim()
        .to_string();
    let mut calls = Vec::new();
    for (at, heading) in nested.iter().enumerate() {
        let (name, error) = if let Some(name) = heading.text.strip_prefix("tool:") {
            (name, false)
        } else if let Some(name) = heading.text.strip_prefix("tool error:") {
            (name, true)
        } else {
            continue;
        };
        let end = nested.get(at + 1).map_or(turn.len(), |next| next.offset);
        let blocks = fenced_blocks(&turn[heading.offset..end]);
        let input = blocks.first().copied().unwrap_or_default();
        let output = clip(blocks.get(1).copied().unwrap_or_default(), TOOL_BYTES);
        let output = if error {
            format!("Error: {output}")
        } else {
            output.to_string()
        };
        let call = ToolCall {
            kind: "function",
            function: Call {
                name: name.trim().to_string(),
                arguments: arguments(input),
            },
        };
        calls.push((call, output));
    }
    (text, calls)
}

/// The text inside each fenced block of `section`. A fence closes on a line of the same backticks
fn fenced_blocks(section: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut open: Option<(&str, usize)> = None;
    let mut at = 0;
    for line in section.split_inclusive('\n') {
        let start = at;
        at += line.len();
        let bare = line.trim_end();
        match open {
            Some((fence, from)) if bare == fence => {
                blocks.push(section[from..start].trim_end_matches('\n'));
                open = None;
            }
            Some(_) => {}
            None => {
                let ticks = bare.len() - bare.trim_start_matches('`').len();
                if ticks >= 3 {
                    open = Some((&bare[..ticks], at));
                }
            }
        }
    }
    blocks
}

/// A JSON object input keeps its keys with each string clipped. Any other input is `{"input": text}`
fn arguments(input: &str) -> Value {
    if let Ok(mut value @ Value::Object(_)) = serde_json::from_str::<Value>(input) {
        clip_strings(&mut value);
        return value;
    }

    let mut map = Map::new();
    map.insert(
        "input".to_string(),
        Value::String(clip(input, TOOL_BYTES).to_string()),
    );
    Value::Object(map)
}

fn clip_strings(value: &mut Value) {
    match value {
        Value::String(text) => {
            let keep = clip(text, TOOL_BYTES).len();
            text.truncate(keep);
        }
        Value::Array(items) => items.iter_mut().for_each(clip_strings),
        Value::Object(map) => map.values_mut().for_each(clip_strings),
        _ => {}
    }
}

/**
 * Each string is redacted alone first, unescaped, so a token or a key block with real newlines
 * matches. Then the whole object is redacted as JSON text, so a rule that needs the key, such as
 * `"password": "..."`, sees it. Text that no longer parses after that goes under `input`
 **/
fn redact_arguments(arguments: &mut Value, count: &mut usize) {
    redact_value(arguments, count);
    let clean = redact(&arguments.to_string());
    if clean.rules.is_empty() {
        return;
    }

    *count += clean.rules.len();
    *arguments = serde_json::from_str(&clean.text).unwrap_or_else(|_| {
        let mut map = Map::new();
        map.insert("input".to_string(), Value::String(clean.text));
        Value::Object(map)
    });
}

fn redact_value(value: &mut Value, count: &mut usize) {
    match value {
        Value::String(text) => {
            let clean = redact(text);
            *count += clean.rules.len();
            *text = clean.text;
        }
        Value::Array(items) => items.iter_mut().for_each(|item| redact_value(item, count)),
        Value::Object(map) => map.values_mut().for_each(|item| redact_value(item, count)),
        _ => {}
    }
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
