//! `~/.codex/sessions/YYYY/MM/DD/rollout-<timestamp>-<uuid>.jsonl`, one JSON record per line

use std::path::Path;
use std::sync::LazyLock;

use anyhow::Result;
use regex::Regex;
use serde_json::Value;

#[cfg(test)]
use super::Session;
use super::{Builder, CODEX, Cx, Meta, Outcome, flatten, jsonl_files, mtime_secs};

/// `event_msg` repeats what `response_item` already carries, and `turn_context` is the system
/// prompt re-sent on every turn
const IGNORED: &[&str] = &["compacted", "event_msg", "turn_context"];

pub(crate) fn collect(cx: &mut Cx<'_>, sessions: &Path) -> Result<()> {
    for (seen, file) in jsonl_files(sessions)?.into_iter().enumerate() {
        if cx.at_limit(seen) {
            return Ok(());
        }

        let Some(id) = session_id(&file) else {
            continue;
        };
        let mtime = mtime_secs(&file);
        if cx.unchanged(CODEX, &id, mtime)? {
            continue;
        }

        cx.jsonl(&file, (CODEX, &id, mtime), &|text| builder(&id, text), line)?;
    }
    Ok(())
}

static UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").expect("uuid regex")
});

/// The id is the uuid in `rollout-<timestamp>-<uuid>`. Reading it from `session_meta` instead would
/// mean opening every file before the mtime check can skip it
fn session_id(file: &Path) -> Option<String> {
    let stem = file.file_stem()?.to_str()?;
    Some(
        UUID.find(stem)
            .map_or_else(|| stem.to_string(), |found| found.as_str().to_string()),
    )
}

#[cfg(test)]
fn parse(id: &str, text: &str) -> Option<Session> {
    builder(id, text).finish()
}

fn builder(id: &str, text: &str) -> Builder {
    let mut builder = Builder::new(CODEX, id);
    for record in text.lines().filter(|record| !record.trim().is_empty()) {
        builder.record();
        line(&mut builder, record);
    }
    builder
}

fn line(builder: &mut Builder, line: &str) {
    let Ok(record) = serde_json::from_str::<Value>(line) else {
        builder.unknown();
        return;
    };
    let Some(kind) = record.get("type").and_then(Value::as_str) else {
        builder.unknown();
        return;
    };
    let payload = record.get("payload");
    builder.stamp(record.get("timestamp").and_then(Value::as_str));

    match kind {
        "session_meta" => {
            meta(builder, payload);
            builder.dropped();
        }
        "response_item" => match payload {
            Some(payload) => item(builder, payload),
            None => builder.unknown(),
        },
        kind if IGNORED.contains(&kind) => {
            if kind == "turn_context" {
                model(builder, payload);
            }
            builder.dropped();
        }
        _ => builder.unknown(),
    }
}

fn meta(builder: &mut Builder, payload: Option<&Value>) {
    let Some(payload) = payload else {
        return;
    };

    builder.describe(Meta {
        cwd: string(payload.get("cwd")),
        branch: string(payload.get("git").and_then(|git| git.get("branch"))),
        ..Meta::default()
    });
}

fn model(builder: &mut Builder, payload: Option<&Value>) {
    let Some(payload) = payload else {
        return;
    };

    builder.describe(Meta {
        model: string(payload.get("model")),
        ..Meta::default()
    });
}

fn item(builder: &mut Builder, payload: &Value) {
    match payload.get("type").and_then(Value::as_str) {
        Some("message") => message(builder, payload),
        Some("reasoning") => {
            let summary = payload
                .get("summary")
                .map(flatten)
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| payload.get("content").map(flatten).unwrap_or_default());
            builder.thinking(&summary);
        }
        Some("function_call" | "custom_tool_call" | "local_shell_call") => {
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("exec");
            let input = payload
                .get("arguments")
                .or_else(|| payload.get("input"))
                .or_else(|| payload.get("action"))
                .map(flatten)
                .unwrap_or_default();
            builder.tool_call(&call_id(payload), name, &input);
        }
        Some("function_call_output" | "custom_tool_call_output" | "local_shell_call_output") => {
            let output = payload.get("output").map(flatten).unwrap_or_default();
            // The output field carries the exit status in its text, so a flag would say less
            builder.tool_output(&call_id(payload), &output, Outcome::Ok);
        }
        Some("web_search_call" | "reasoning_encrypted") => builder.dropped(),
        _ => builder.unknown(),
    }
}

fn call_id(payload: &Value) -> String {
    payload
        .get("call_id")
        .or_else(|| payload.get("id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// The developer role is the harness system prompt, which every session repeats. Each content block
/// goes through the prefilter on its own, since a turn mixes the real prompt with injected context
fn message(builder: &mut Builder, payload: &Value) {
    let user = match payload.get("role").and_then(Value::as_str) {
        Some("user") => true,
        Some("assistant") => false,
        Some("developer" | "system") => {
            builder.dropped();
            return;
        }
        _ => {
            builder.unknown();
            return;
        }
    };

    let blocks = match payload.get("content") {
        Some(Value::Array(blocks)) => blocks.iter().map(flatten).collect(),
        Some(other) => vec![flatten(other)],
        None => {
            builder.unknown();
            return;
        }
    };
    for block in blocks {
        if user {
            builder.user(&block);
        } else {
            builder.assistant(&block);
        }
    }
}

fn string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::session::{self, Turn};

    const FIXTURE: &str = include_str!("../../../tests/fixtures/sessions/codex.jsonl");

    fn fixture() -> String {
        session::with_home(FIXTURE, Path::new("/home/alice"))
    }

    #[test]
    fn parses_the_fixture_and_counts_what_it_skipped() {
        let session = parse("s2", &fixture()).unwrap();

        assert_eq!(session.counts.records, 16);
        assert_eq!(session.counts.unknown, 3);
        assert_eq!(session.counts.dropped, 8);

        assert_eq!(session.cwd.as_deref(), Some("/home/alice/Projects/webapp"));
        assert_eq!(session.branch.as_deref(), Some("fix-login-form"));
        assert_eq!(session.model.as_deref(), Some("gpt-5.2-codex"));
        assert_eq!(session.started.as_deref(), Some("2026-10-28T11:40:00.806Z"));
        assert_eq!(session.updated.as_deref(), Some("2026-10-28T11:40:33Z"));
        assert_eq!(
            session.title.as_deref(),
            Some("Rebase onto main and report what the README still misses.")
        );
    }

    #[test]
    fn keeps_the_prompt_and_drops_the_injected_context_around_it() {
        let session = parse("s2", &fixture()).unwrap();
        let users: Vec<&str> = session
            .turns
            .iter()
            .filter_map(|turn| match turn {
                Turn::User(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            users,
            ["Rebase onto main and report what the README still misses."]
        );
    }

    #[test]
    fn reads_reasoning_summaries_and_both_tool_call_shapes() {
        let session = parse("s2", &fixture()).unwrap();

        let thinking: Vec<&str> = session
            .turns
            .iter()
            .filter_map(|turn| match turn {
                Turn::Thinking(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(thinking.len(), 1);
        assert!(thinking[0].contains("Starting the rebase"), "{thinking:?}");

        let tools: Vec<(&str, &str)> = session
            .turns
            .iter()
            .filter_map(|turn| match turn {
                Turn::Tool { name, output, .. } => Some((name.as_str(), output.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].0, "exec_command");
        assert!(tools[0].1.contains("Successfully rebased"), "{tools:?}");
        assert_eq!(tools[1].0, "apply_patch");
        assert!(tools[1].1.contains("M README.md"), "{tools:?}");
    }

    #[test]
    fn takes_the_session_id_from_the_rollout_name() {
        assert_eq!(
            session_id(Path::new(
                "/x/rollout-2026-03-03T08-40-00-01900000-0000-7000-8000-000000000002.jsonl"
            ))
            .as_deref(),
            Some("01900000-0000-7000-8000-000000000002")
        );
        assert_eq!(
            session_id(Path::new("/x/rollout-no-uuid.jsonl")).as_deref(),
            Some("rollout-no-uuid")
        );
    }
}
