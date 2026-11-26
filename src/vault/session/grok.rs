//! `~/.grok/sessions/<cwd, URL-encoded>/<session id>/updates.jsonl`, ACP `session/update` notifications

use std::path::{Path, PathBuf};
use std::{fs, str};

use anyhow::{Context, Result};
use serde_json::Value;

use super::{Builder, Cx, GROK, Meta, Session, flatten, hash, mtime_secs};

/// Updates that carry no conversation: hook runs, plans, mode and command bookkeeping
const IGNORED: &[&str] = &[
    "hook_execution",
    "plan",
    "available_commands_update",
    "current_mode_update",
    "usage_update",
    "session_info_update",
    "tool_call_update",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    User,
    Agent,
    Thought,
}

pub(crate) fn collect(cx: &mut Cx<'_>, sessions: &Path) -> Result<()> {
    for (seen, (cwd, file, id)) in session_files(sessions)?.into_iter().enumerate() {
        if cx.at_limit(seen) {
            return Ok(());
        }

        let mtime = mtime_secs(&file);
        if cx.unchanged(GROK, &id, mtime)? {
            continue;
        }

        let bytes = fs::read(&file).with_context(|| format!("read {}", file.display()))?;
        let text = String::from_utf8_lossy(&bytes);
        match parse(&id, &cwd, &text) {
            Some(session) => cx.store(&session, hash(&bytes), mtime)?,
            None => cx.ignore(GROK, &id, mtime)?,
        }
    }
    Ok(())
}

/// `(decoded cwd, updates.jsonl, session id)` for every session, in a stable order
fn session_files(root: &Path) -> Result<Vec<(String, PathBuf, String)>> {
    let mut out = Vec::new();
    let folders = fs::read_dir(root).with_context(|| format!("read {}", root.display()))?;
    for folder in folders.flatten() {
        let name = folder.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || !folder.path().is_dir() {
            continue;
        }

        let cwd = decode(&name);
        let Ok(children) = fs::read_dir(folder.path()) else {
            continue;
        };
        for child in children.flatten() {
            let file = child.path().join("updates.jsonl");
            let id = child.file_name().to_string_lossy().to_string();
            if file.is_file() {
                out.push((cwd.clone(), file, id));
            }
        }
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(out)
}

/// Percent-decoding of the folder name, and anything that is not valid UTF-8 stays lossy
fn decode(name: &str) -> String {
    let bytes = name.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = bytes
            .get(at + 1..at + 3)
            .and_then(|pair| str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match (bytes[at], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                at += 3;
            }
            (byte, _) => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn parse(id: &str, cwd: &str, text: &str) -> Option<Session> {
    let mut builder = Builder::new(GROK, id);
    builder.describe(Meta {
        cwd: Some(cwd.to_string()).filter(|cwd| !cwd.is_empty()),
        ..Meta::default()
    });
    let mut chunk: Option<(Kind, String)> = None;

    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        builder.record();
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            builder.unknown();
            continue;
        };
        let Some(update) = record.pointer("/params/update") else {
            builder.unknown();
            continue;
        };
        let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
            builder.unknown();
            continue;
        };
        builder.stamp(record.get("timestamp").and_then(Value::as_str));

        let streamed = match kind {
            "user_message_chunk" => Some(Kind::User),
            "agent_message_chunk" => Some(Kind::Agent),
            "agent_thought_chunk" => Some(Kind::Thought),
            _ => None,
        };
        if let Some(streamed) = streamed {
            let piece = update.get("content").map(flatten).unwrap_or_default();
            match &mut chunk {
                Some((open, text)) if *open == streamed => text.push_str(&piece),
                _ => {
                    flush(&mut builder, chunk.take());
                    chunk = Some((streamed, piece));
                }
            }
            continue;
        }

        flush(&mut builder, chunk.take());
        match kind {
            "tool_call" => {
                let name = ["title", "kind"]
                    .iter()
                    .find_map(|key| update.get(*key).and_then(Value::as_str))
                    .unwrap_or("tool");
                let input = update.get("rawInput").map(flatten).unwrap_or_default();
                let call = update
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                builder.tool_call(call, name, &input);
            }
            kind if IGNORED.contains(&kind) => builder.dropped(),
            _ => builder.unknown(),
        }
    }
    flush(&mut builder, chunk);
    builder.finish()
}

fn flush(builder: &mut Builder, chunk: Option<(Kind, String)>) {
    match chunk {
        Some((Kind::User, text)) => builder.user(&text),
        Some((Kind::Agent, text)) => builder.assistant(&text),
        Some((Kind::Thought, text)) => builder.thinking(&text),
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::session::Turn;

    const FIXTURE: &str = include_str!("../../../tests/fixtures/sessions/grok.jsonl");

    #[test]
    fn joins_chunks_into_turns_drops_hooks_and_counts_unknown_kinds() {
        let session = parse("s4", "/home/alice/.worktrees/shop/gh-issue-9", FIXTURE).unwrap();

        assert_eq!(session.counts.records, 11);
        assert_eq!(session.counts.unknown, 3);
        assert_eq!(session.counts.dropped, 2);
        assert_eq!(
            session.turns,
            vec![
                Turn::User("Fix the parser please".to_string()),
                Turn::Assistant("Looking at the file now.".to_string()),
                Turn::Tool {
                    name: "Read file".to_string(),
                    input: r#"{"path":"src/lib.rs"}"#.to_string(),
                    output: String::new(),
                    error: false,
                },
                Turn::Assistant("Done.".to_string()),
            ]
        );
        assert_eq!(session.started.as_deref(), Some("2026-10-29T10:00:00Z"));
        assert_eq!(session.title.as_deref(), Some("Fix the parser please"));
    }

    #[test]
    fn decodes_the_cwd_folder_name() {
        assert_eq!(
            decode("%2FUsers%2Falice%2F.worktrees%2Fshop%2Fgh-issue-9"),
            "/Users/alice/.worktrees/shop/gh-issue-9"
        );
        assert_eq!(decode("%2Fa%20b%zz"), "/a b%zz");
    }
}
