//! `~/.claude/projects/<encoded-cwd>/<session-uuid>.jsonl`, one JSON record per line

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::Value;

#[cfg(test)]
use super::Session;
use super::{Builder, CLAUDE, Cx, Meta, Outcome, flatten, jsonl_files, mtime_secs};
use crate::vault::import;

/// Records that carry conversation or metadata we keep
const PARSED: &[&str] = &["user", "assistant", "ai-title", "custom-title"];

/// Records that are harness bookkeeping. Known, so a new one of these is not counted as unknown
const IGNORED: &[&str] = &[
    "agent-name",
    "agent-setting",
    "api-request",
    "api-request-blob",
    "api-request-shape",
    "artifact-autoreact-ledger",
    "artifact-comment-monitor",
    "atis-latch",
    "attachment",
    "bridge-session",
    "compact-boundary",
    "cost-state",
    "diagnostic",
    "file-history-delta",
    "file-history-snapshot",
    "fork-context-ref",
    "frame-link",
    "last-prompt",
    "mode",
    "permission-mode",
    "pr-link",
    "progress",
    "queue-operation",
    "relocated",
    "summary",
    "system",
    "worktree-state",
];

pub(crate) fn collect(cx: &mut Cx<'_>, projects: &Path) -> Result<()> {
    let mut dirs: Vec<_> = fs::read_dir(projects)
        .with_context(|| format!("read {}", projects.display()))?
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect();
    dirs.sort();

    let mut seen = 0;
    for dir in dirs {
        let Some(encoded) = dir.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        // An unmapped dir is a tmp, scratch or job checkout, the same rule the memory import uses
        let repo = import::repo_for(encoded, &cx.roots, &cx.repos);

        for file in jsonl_files(&dir)? {
            if cx.at_limit(seen) {
                return Ok(());
            }

            seen += 1;
            collect_file(cx, &file, repo.as_ref())?;
        }
    }
    Ok(())
}

/// One transcript. `repo` is the repo its project folder maps to, None for scratch work
pub(crate) fn collect_file(cx: &mut Cx<'_>, file: &Path, repo: Option<&String>) -> Result<()> {
    let Some(id) = file.file_stem().and_then(|stem| stem.to_str()) else {
        return Ok(());
    };
    let mtime = mtime_secs(file);
    if cx.unchanged(CLAUDE, id, mtime)? {
        return Ok(());
    }
    if repo.is_none() {
        return cx.ignore(CLAUDE, id, mtime);
    }

    cx.jsonl(
        file,
        (CLAUDE, id, mtime),
        &|text| builder(id, repo.cloned(), text),
        line,
    )
}

/// The repo of a transcript's project folder, the same rule `collect` uses
pub(crate) fn repo_of(cx: &Cx<'_>, file: &Path) -> Option<String> {
    let encoded = file.parent()?.file_name()?.to_str()?;
    import::repo_for(encoded, &cx.roots, &cx.repos)
}

#[cfg(test)]
fn parse(id: &str, repo: Option<String>, text: &str) -> Option<Session> {
    builder(id, repo, text).finish()
}

fn builder(id: &str, repo: Option<String>, text: &str) -> Builder {
    let mut builder = Builder::new(CLAUDE, id);
    builder.describe(Meta {
        project: repo,
        ..Meta::default()
    });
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
    if !PARSED.contains(&kind) {
        if IGNORED.contains(&kind) {
            builder.dropped();
        } else {
            builder.unknown();
        }
        return;
    }

    builder.stamp(record.get("timestamp").and_then(Value::as_str));
    meta(builder, &record);
    match kind {
        "ai-title" | "custom-title" => {
            let field = if kind == "ai-title" {
                "aiTitle"
            } else {
                "customTitle"
            };
            builder.title(record.get(field).and_then(Value::as_str).unwrap_or(""));
            builder.dropped();
        }
        "user" => user(builder, &record),
        _ => assistant(builder, &record),
    }
}

fn meta(builder: &mut Builder, record: &Value) {
    builder.describe(Meta {
        cwd: text(record.get("cwd")),
        branch: text(record.get("gitBranch")),
        model: text(
            record
                .get("message")
                .and_then(|message| message.get("model"))
                .or_else(|| record.get("requestedModel")),
        ),
        // A sub-agent transcript, `<parent>/subagents/agent-<id>.jsonl`, carries its parent's id
        parent: text(record.get("sessionId"))
            .filter(|_| record.get("isSidechain").and_then(Value::as_bool) == Some(true)),
        ..Meta::default()
    });
}

fn text(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|text| !text.is_empty())
}

fn user(builder: &mut Builder, record: &Value) {
    if record.get("isMeta").and_then(Value::as_bool) == Some(true) {
        builder.dropped();
        return;
    }

    let content = record
        .get("message")
        .and_then(|message| message.get("content"));
    if record.get("isCompactSummary").and_then(Value::as_bool) == Some(true) {
        let at = record.get("timestamp").and_then(Value::as_str);
        match content {
            Some(Value::String(text)) => builder.summary(text, at),
            Some(blocks @ Value::Array(_)) => builder.summary(&flatten(blocks), at),
            _ => builder.unknown(),
        }
        return;
    }

    match content {
        Some(Value::String(text)) => builder.user(text),
        Some(Value::Array(blocks)) => {
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => builder.user(&flatten(block)),
                    Some("tool_result") => tool_result(builder, block),
                    Some("image" | "document" | "thinking") => builder.dropped(),
                    _ => builder.unknown(),
                }
            }
        }
        _ => builder.unknown(),
    }
}

fn tool_result(builder: &mut Builder, block: &Value) {
    let id = block
        .get("tool_use_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let outcome = if block.get("is_error").and_then(Value::as_bool) == Some(true) {
        Outcome::Failed
    } else {
        Outcome::Ok
    };
    let output = block.get("content").map(flatten).unwrap_or_default();
    builder.tool_output(id, &output, outcome);
}

fn assistant(builder: &mut Builder, record: &Value) {
    let Some(Value::Array(blocks)) = record
        .get("message")
        .and_then(|message| message.get("content"))
    else {
        builder.unknown();
        return;
    };

    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => builder.assistant(&flatten(block)),
            Some("thinking") => builder.thinking(
                block
                    .get("thinking")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ),
            Some("tool_use") => {
                let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let input = block
                    .get("input")
                    .map(ToString::to_string)
                    .unwrap_or_default();
                builder.tool_call(id, name, &input);
            }
            Some("redacted_thinking" | "server_tool_use" | "web_search_tool_result") => {
                builder.dropped();
            }
            _ => builder.unknown(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::session::{self, Turn};

    const FIXTURE: &str = include_str!("../../../tests/fixtures/sessions/claude.jsonl");

    fn fixture() -> String {
        session::with_home(FIXTURE, Path::new("/home/alice"))
    }

    #[test]
    fn parses_the_fixture_and_counts_what_it_skipped() {
        let session = parse("s1", Some("webapp".to_string()), &fixture()).unwrap();

        assert_eq!(session.counts.records, 15);
        assert_eq!(session.counts.unknown, 4);
        assert_eq!(session.counts.dropped, 6);
        assert_eq!(session.counts.truncated, 0);

        assert_eq!(
            session.title.as_deref(),
            Some("Why the report page is slow")
        );
        assert_eq!(session.cwd.as_deref(), Some("/home/alice/Projects/webapp"));
        assert_eq!(session.branch.as_deref(), Some("main"));
        assert_eq!(session.model.as_deref(), Some("claude-opus-5"));
        assert_eq!(session.started.as_deref(), Some("2026-10-28T10:00:00Z"));
        assert_eq!(session.updated.as_deref(), Some("2026-10-28T10:00:40Z"));

        let kinds: Vec<&str> = session
            .turns
            .iter()
            .map(|turn| match turn {
                Turn::User(_) => "user",
                Turn::Assistant(_) => "assistant",
                Turn::Summary { .. } => "summary",
                Turn::Thinking(_) => "thinking",
                Turn::Tool { .. } => "tool",
            })
            .collect();
        assert_eq!(
            kinds,
            ["user", "thinking", "assistant", "tool", "tool", "assistant"]
        );
    }

    #[test]
    fn pairs_a_tool_result_with_the_call_that_made_it() {
        let session = parse("s1", None, &fixture()).unwrap();
        let tools: Vec<_> = session
            .turns
            .iter()
            .filter_map(|turn| match turn {
                Turn::Tool {
                    name,
                    input,
                    output,
                    error,
                } => Some((name.as_str(), input.as_str(), output.as_str(), *error)),
                _ => None,
            })
            .collect();

        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].0, "Bash");
        assert!(tools[0].1.contains("build_report.py"), "{:?}", tools[0].1);
        assert!(tools[0].2.contains("score 62"), "{:?}", tools[0].2);
        assert!(!tools[0].3);
        assert_eq!(tools[1].0, "Read");
        assert_eq!(tools[1].2, "File does not exist");
        assert!(tools[1].3);
    }

    #[test]
    fn drops_meta_turns_and_bare_system_reminders() {
        let session = parse("s1", None, &fixture()).unwrap();
        let text = session
            .turns
            .iter()
            .filter_map(|turn| match turn {
                Turn::User(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(text, "why is the report page slow");
    }

    #[test]
    fn reads_the_title_the_owner_typed_and_ignores_worktree_bookkeeping() {
        let lines = [
            r#"{"type":"custom-title","customTitle":"tokio runtime async guide"}"#,
            r#"{"type":"worktree-state","worktreeSession":{"worktreeName":"dca-fixes"}}"#,
            r#"{"type":"relocated","relocatedCwd":"/home/alice/Projects/webapp"}"#,
            r#"{"type":"user","message":{"role":"user","content":"explain tokio"}}"#,
        ];
        let session = parse("s1", Some("webapp".to_string()), &lines.join("\n")).unwrap();

        assert_eq!(session.title.as_deref(), Some("tokio runtime async guide"));
        assert_eq!(session.counts.unknown, 0, "{:?}", session.counts);
        assert_eq!(session.counts.records, 4);
    }

    #[test]
    fn a_compaction_summary_is_kept_under_its_own_heading_and_is_never_a_user_turn() {
        let lines = [
            r#"{"type":"user","timestamp":"2026-11-18T14:00:00Z","message":{"role":"user","content":"make the sync work under bash"}}"#,
            r#"{"type":"assistant","timestamp":"2026-11-18T14:05:00Z","message":{"content":[{"type":"text","text":"I will look at the justfile."}]}}"#,
            r#"{"type":"compact-boundary","timestamp":"2026-11-18T14:20:00Z"}"#,
            r#"{"type":"user","timestamp":"2026-11-18T14:20:01Z","isCompactSummary":true,"isVisibleInTranscriptOnly":true,"message":{"role":"user","content":"This session is being continued from a previous conversation that ran out of context.\n\nSummary:\n1. Primary Request and Intent:\n   The owner wants just sync to run under bash."}}"#,
            r#"{"type":"user","timestamp":"2026-11-18T14:30:00Z","message":{"role":"user","content":"now try it on the vps"}}"#,
        ];
        let session = parse("s1", Some("workbench".to_string()), &lines.join("\n")).unwrap();

        assert_eq!(
            session.title.as_deref(),
            Some("make the sync work under bash")
        );
        let summary = session.turns.iter().find_map(|turn| match turn {
            Turn::Summary { at, text } => Some((at.as_deref(), text.as_str())),
            _ => None,
        });
        let (at, text) = summary.expect("the summary is kept");
        assert_eq!(at, Some("2026-11-18T14:20:01Z"));
        assert!(text.contains("just sync to run under bash"), "{text}");
        let users: Vec<_> = session
            .turns
            .iter()
            .filter_map(|turn| match turn {
                Turn::User(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            users,
            ["make the sync work under bash", "now try it on the vps"]
        );

        let doc = session::render(&session, "workbench");
        assert!(
            doc.contains("\n## summary at 2026-11-18T14:20:01Z\n\nThis session is being continued"),
            "{doc}"
        );
        assert_eq!(doc.matches("\n## user\n").count(), 2, "{doc}");
        // The header counts the summary as dropped, as it did when the summary was boilerplate
        assert!(
            doc.contains("turns: 3, records: 5, unknown: 0, dropped: 2, truncated: 0"),
            "{doc}"
        );

        // A summary record with no time of its own takes no other record's time
        let untimed = [
            lines[0],
            r#"{"type":"user","isCompactSummary":true,"message":{"role":"user","content":"Summary:\n1. Primary Request and Intent: none"}}"#,
        ];
        let session = parse("s2", Some("workbench".to_string()), &untimed.join("\n")).unwrap();
        let doc = session::render(&session, "workbench");
        assert!(doc.contains("\n## summary at unknown\n"), "{doc}");
    }

    #[test]
    fn a_sub_agent_transcript_names_its_parent_and_a_main_one_does_not() {
        let parent = "8ad69dfb-d42d-4d88-ad1d-87e5988d0dab";
        let lines = [
            format!(
                r#"{{"type":"user","isSidechain":true,"agentId":"a5001","sessionId":"{parent}","message":{{"role":"user","content":"review the parser"}}}}"#
            ),
            format!(
                r#"{{"type":"assistant","isSidechain":true,"agentId":"a5001","sessionId":"{parent}","message":{{"content":[{{"type":"text","text":"it reads every line"}}]}}}}"#
            ),
        ];
        let session = parse("agent-a5001", Some("webapp".to_string()), &lines.join("\n")).unwrap();
        assert_eq!(session.parent.as_deref(), Some(parent));
        let doc = session::render(&session, "webapp");
        assert!(
            doc.contains(&format!("parent: \"claude:session/{parent}\"\n")),
            "{doc}"
        );
        let indexed = crate::parse("raw/claude/2026-11/agent-a5001.md", &doc);
        assert_eq!(
            indexed.frontmatter.get("parent").and_then(|v| v.as_str()),
            Some(format!("claude:session/{parent}").as_str())
        );

        // A main transcript carries its own id, and a resumed one is no sidechain
        let main = [
            format!(
                r#"{{"type":"user","isSidechain":false,"sessionId":"{parent}","message":{{"role":"user","content":"review the parser"}}}}"#
            ),
            r#"{"type":"user","isSidechain":true,"sessionId":"s1","message":{"role":"user","content":"and the tests"}}"#.to_string(),
        ];
        let session = parse("s1", Some("webapp".to_string()), &main.join("\n")).unwrap();
        assert_eq!(session.parent, None);
        assert!(
            !session::render(&session, "webapp").contains("parent:"),
            "{session:?}"
        );
    }

    #[test]
    fn an_empty_file_parses_to_nothing() {
        assert!(parse("s1", Some("webapp".to_string()), "").is_none());
        assert!(parse("s1", None, "\n\n").is_none());
    }
}
