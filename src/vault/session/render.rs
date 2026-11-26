use std::fmt::Write as _;

use super::{Session, Turn};
use crate::text::frontmatter::upsert_fields;
use crate::text::marks::{SUMMARY_HEADING, UNKNOWN_TIME};

/// `yyyy-mm` from an RFC 3339 stamp, or `unknown` when the session carries no usable timestamp
pub(super) fn month_of(started: Option<&str>) -> String {
    let month = started.unwrap_or("").get(..7).unwrap_or("");
    let shaped = month.len() == 7
        && month.as_bytes()[4] == b'-'
        && month[..4].bytes().all(|b| b.is_ascii_digit())
        && month[5..].bytes().all(|b| b.is_ascii_digit());
    if shaped {
        month.to_string()
    } else {
        "unknown".to_string()
    }
}

pub fn render(session: &Session, project: &str) -> String {
    let title = session
        .title
        .clone()
        .unwrap_or_else(|| format!("{} session {}", session.agent, session.id));

    let mut body = format!("# {title}\n\n");
    for (label, value) in [
        ("model", session.model.as_deref()),
        ("cwd", session.cwd.as_deref()),
        ("branch", session.branch.as_deref()),
    ] {
        if let Some(value) = value {
            let _ = writeln!(body, "{label}: {value}");
        }
    }
    let counts = session.counts;
    let _ = writeln!(
        body,
        "turns: {}, records: {}, unknown: {}, dropped: {}, truncated: {}",
        session
            .turns
            .iter()
            .filter(|turn| !matches!(turn, Turn::Summary { .. }))
            .count(),
        counts.records,
        counts.unknown,
        counts.dropped,
        counts.truncated
    );

    render_turns(&session.turns, &mut body);

    let source = format!("{}:session/{}", session.agent, session.id);
    // The parent's own `source`, which search looks a session up by
    let parent = session
        .parent
        .as_ref()
        .map(|parent| format!("{}:session/{parent}", session.agent));
    let mut fields: Vec<(&str, &str)> = vec![
        ("name", &session.id),
        ("title", &title),
        ("type", "session"),
        ("scope", "project"),
        ("project", project),
        ("status", "active"),
        ("source", &source),
        ("agent", &session.agent),
    ];
    if let Some(parent) = parent.as_deref() {
        fields.push(("parent", parent));
    }
    if let Some(created) = session.started.as_deref() {
        fields.push(("created", created));
    }
    if let Some(updated) = session.updated.as_deref() {
        fields.push(("updated", updated));
    }
    upsert_fields(&body, &fields)
}

/// The turns as transcript sections, the part of a transcript an append adds to
pub(super) fn render_turns(turns: &[Turn], body: &mut String) {
    for turn in turns {
        match turn {
            Turn::User(text) => _ = write!(body, "\n## user\n\n{text}\n"),
            Turn::Assistant(text) => _ = write!(body, "\n## assistant\n\n{text}\n"),
            Turn::Summary { at, text } => {
                let at = at.as_deref().unwrap_or(UNKNOWN_TIME);
                _ = write!(body, "\n## {SUMMARY_HEADING}{at}\n\n{text}\n");
            }
            Turn::Thinking(text) => _ = write!(body, "\n### thinking\n\n{text}\n"),
            Turn::Tool {
                name,
                input,
                output,
                error,
            } => {
                let heading = if *error { "tool error" } else { "tool" };
                let _ = write!(body, "\n### {heading}: {name}\n\n");
                body.push_str(&block(input));
                if !output.is_empty() {
                    body.push('\n');
                    body.push_str(&block(output));
                }
            }
        }
    }
}

/// Tool input and output are quoted verbatim, so the fence has to outrun any backtick run inside
fn block(text: &str) -> String {
    let longest = text
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or(0)
        .max(2);
    let fence = "`".repeat(longest + 1);
    format!("{fence}\n{}\n{fence}\n", text.trim_end())
}

#[cfg(test)]
mod tests {

    use std::path::Path;

    use super::{month_of, render};

    use crate::text::marks::{CLAUDE, OPENCODE, without_summaries};
    use crate::vault::session::builder::{Meta, Outcome};
    use crate::vault::session::{Builder, Session, Turn};

    /**
     * A long session with the summaries in `at`, the first in the middle and the second near the
     * end. Each is followed by thinking and tool calls, as an automatic compaction is, and the
     * session ends in tool calls
     **/
    fn compacted(at: &[&str]) -> String {
        let summary = |at: &str| {
            Turn::Summary {
            at: Some(at.into()),
            text: "This session is being continued.\n\nSummary:\n1. Primary Request and Intent: the okapisummaryword plan. See [[summary-link]].".into(),
        }
        };
        let work = |n: usize| {
            [
                Turn::Thinking(format!("thinking {n} about the walrusthinkword")),
                Turn::Tool {
                    name: "Bash".into(),
                    input: format!("{{\"command\":\"ls shed{n}\"}}"),
                    output: "narwhaltoolword paddles".into(),
                    error: false,
                },
                Turn::Tool {
                    name: "Read".into(),
                    input: "{\"file_path\":\"missing.md\"}".into(),
                    output: "File does not exist".into(),
                    error: true,
                },
            ]
        };
        let mut turns = Vec::new();
        for n in 0..40 {
            if let (20, Some(first)) = (n, at.first()) {
                turns.push(summary(first));
            }
            if n == 20 {
                turns.extend(work(n));
            }
            turns.push(Turn::User(format!("ask {n} about the kayak shed")));
            turns.push(Turn::Assistant(format!(
                "answer {n}: {}",
                "the paddles hang on the left wall. ".repeat(30)
            )));
        }
        if let Some(last) = at.get(1) {
            turns.push(summary(last));
        }
        turns.extend(work(40));
        let session = Session {
            agent: CLAUDE.into(),
            id: "c1".into(),
            title: Some("Kayak shed".into()),
            turns,
            ..Session::default()
        };
        render(&session, "shop")
    }

    #[test]
    fn compaction_summaries_stay_in_the_file_and_out_of_every_chunk_and_link() {
        let with = compacted(&["2026-11-18T12:00:00Z", "2026-11-18T13:00:00Z"]);
        let without = compacted(&[]);
        assert_eq!(with.matches("okapisummaryword").count(), 2);
        assert!(
            with.contains("\n## summary at 2026-11-18T13:00:00Z\n"),
            "{with}"
        );
        assert_eq!(without_summaries(&with), without);

        let path = Path::new("sessions/claude/2026-11/c1.md");
        let (kept, plain) = (
            crate::parse_session(path, &with),
            crate::parse(path, &without),
        );
        let all: String = kept
            .chunks
            .iter()
            .map(|chunk| chunk.text.as_str())
            .collect();
        for word in ["walrusthinkword", "narwhaltoolword", "File does not exist"] {
            assert!(all.matches(word).count() >= 2, "{word}");
        }
        let texts = |doc: &crate::ParsedDoc| -> Vec<(String, Vec<String>)> {
            doc.chunks
                .iter()
                .map(|chunk| (chunk.text.clone(), chunk.heading_path.clone()))
                .collect()
        };
        assert!(kept.chunks.len() > 3, "{}", kept.chunks.len());
        assert_eq!(texts(&kept), texts(&plain));
        assert!(kept.links.is_empty(), "{:?}", kept.links);
        // An offset still finds its chunk in the file, unless the chunk spans a summary
        let body = &with[kept.body_offset..];
        let found = kept
            .chunks
            .iter()
            .filter(|chunk| body[chunk.start..].starts_with(&chunk.text))
            .count();
        assert!(
            found + 2 >= kept.chunks.len(),
            "{found} of {}",
            kept.chunks.len()
        );
    }

    #[test]
    fn tool_blocks_outrun_backticks_in_the_output() {
        let mut builder = Builder::new(OPENCODE, "s3");
        builder.tool("bash", "cat README.md", "```\nfenced\n```", Outcome::Ok);
        let out = render(&builder.finish().unwrap(), "webapp");
        assert!(out.contains("### tool: bash"), "{out}");
        assert!(out.contains("````\n```\nfenced\n```\n````"), "{out}");
    }

    #[test]
    fn render_writes_frontmatter_and_quotes_the_title() {
        let mut builder = Builder::new(CLAUDE, "abc-123");
        builder.title("Fix: the parser, part 2");
        builder.describe(Meta {
            model: Some("claude-opus-5".to_string()),
            cwd: Some("/home/alice/Projects/webapp".to_string()),
            branch: Some("main".to_string()),
            ..Meta::default()
        });
        builder.stamp(Some("2026-10-29T10:00:00Z"));
        builder.stamp(Some("2026-10-29T11:00:00Z"));
        builder.user("why is it slow");
        builder.thinking("because of the index");
        builder.assistant("the index is cold");

        let out = render(&builder.finish().unwrap(), "webapp");
        for expected in [
            "name: abc-123\n",
            "title: \"Fix: the parser, part 2\"\n",
            "type: session\n",
            "scope: project\n",
            "project: webapp\n",
            "source: \"claude:session/abc-123\"\n",
            "agent: claude\n",
            "created: \"2026-10-29T10:00:00Z\"\n",
            "# Fix: the parser, part 2\n",
            "model: claude-opus-5\n",
            "branch: main\n",
            "## user\n\nwhy is it slow\n",
            "### thinking\n\nbecause of the index\n",
            "## assistant\n\nthe index is cold\n",
        ] {
            assert!(out.contains(expected), "{expected:?} missing from {out}");
        }

        let doc = crate::parse("raw/claude/2026-10/abc-123.md", &out);
        assert_eq!(doc.title, "Fix: the parser, part 2");
        assert_eq!(doc.doc_type.as_deref(), Some("session"));
        assert_eq!(doc.project.as_deref(), Some("webapp"));
        assert!(doc.warnings.is_empty(), "{:?}", doc.warnings);
    }

    #[test]
    fn month_comes_from_the_start_time() {
        assert_eq!(month_of(Some("2026-10-29T10:00:00Z")), "2026-10");
        assert_eq!(month_of(Some("2026-10")), "2026-10");
        assert_eq!(month_of(Some("not a date")), "unknown");
        assert_eq!(month_of(None), "unknown");
    }
}
