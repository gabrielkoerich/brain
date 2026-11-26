use std::fmt::Write as _;
use std::mem;

use super::esc;
use crate::serve::render::{self, Links};
use crate::text::frontmatter;
use crate::text::marks::summary_time;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fold {
    Thinking,
    Tool,
    /// A tool call that failed, shown in the error colour
    Error,
}

enum Block {
    Head(String),
    Turn(&'static str, String),
    /// A compaction summary with the time from its heading
    Summary(String, String),
    Fold(String, Fold, String),
}

/// A session with this many prompts gets the Jump to menu of its prompts
const JUMP_MIN: usize = 3;

const JUMP_CHARS: usize = 80;

const SUMMARY_CHARS: usize = 80;

/// Reads back the markdown `session::render` writes: `## user`, `## assistant`, `### thinking`
/// and `### tool: <name>` headings, with tool input and output in fences that may hold headings
pub(super) fn session_body(content: &str, links: &dyn Links) -> String {
    let body = frontmatter::body(content);
    let mut blocks = vec![Block::Head(String::new())];
    let mut fence: Option<String> = None;
    for line in body.lines() {
        if let Some(open) = &fence {
            if line.trim_end() == open {
                fence = None;
            }
        } else if line.starts_with("```") {
            let ticks = line.len() - line.trim_start_matches('`').len();
            fence = Some("`".repeat(ticks));
        } else if let Some(block) = turn_heading(line) {
            blocks.push(block);
            continue;
        }

        match blocks.last_mut() {
            Some(
                Block::Head(text)
                | Block::Turn(_, text)
                | Block::Summary(_, text)
                | Block::Fold(_, _, text),
            ) => {
                text.push_str(line);
                text.push('\n');
            }
            None => {}
        }
    }

    let mut model = None;
    let mut head = String::new();
    let mut prompts = Vec::new();
    let mut turns = String::new();
    let mut run = Vec::new();
    // The agent line shows once above each run of agent turns and tool calls
    let mut agent_run = false;
    for block in blocks {
        if let Block::Fold(label, fold, text) = block {
            if !agent_run {
                turns.push_str(&agent_line(model.as_deref()));
                agent_run = true;
            }

            run.push((fold, fold_html(&label, fold, &text)));
            continue;
        }

        flush_run(&mut run, &mut turns);
        match block {
            Block::Head(text) => {
                model = text
                    .lines()
                    .find_map(|line| line.strip_prefix("model: "))
                    .map(str::to_string);
                head = text;
            }
            Block::Turn("user", text) => {
                agent_run = false;
                prompts.push(prompt_line(&text));
                let _ = write!(
                    turns,
                    "<div class=\"turn user\" id=\"turn-{}\"><p class=\"who sr\">User</p><div class=\"md\">{}</div></div>",
                    prompts.len(),
                    render::markdown(&text, links)
                );
            }
            Block::Turn(role, text) => {
                if !agent_run {
                    turns.push_str(&agent_line(model.as_deref()));
                    agent_run = true;
                }

                let _ = write!(
                    turns,
                    "<div class=\"turn {role}\"><div class=\"md\">{}</div></div>",
                    render::markdown(&text, links)
                );
            }
            Block::Summary(at, text) => {
                agent_run = false;
                let label = match clock(&at) {
                    Some(time) => format!(" at {time}"),
                    None => String::new(),
                };
                let _ = write!(
                    turns,
                    "<div class=\"turn summary\"><p class=\"who\" title=\"{}\"><b>Summary</b>{label}</p><div class=\"md\">{}</div></div>",
                    esc(&at),
                    render::markdown(&text, links)
                );
            }
            Block::Fold(..) => {}
        }
    }
    flush_run(&mut run, &mut turns);

    let mut jump = String::new();
    if prompts.len() >= JUMP_MIN {
        let _ = write!(
            jump,
            "<details class=\"jump\"><summary>Jump to · {} prompts</summary><ol class=\"jump-menu\">",
            prompts.len()
        );
        for (at, line) in prompts.iter().enumerate() {
            let _ = write!(
                jump,
                "<li><a href=\"#turn-{}\" title=\"{}\">{}</a></li>",
                at + 1,
                esc(line),
                esc(line)
            );
        }
        jump.push_str("</ol></details>");
    }
    format!(
        "{}<div class=\"session\"><div class=\"turns\">{turns}</div></div>",
        session_head(&head, &jump, links)
    )
}

/// The muted line above a run of agent turns
fn agent_line(model: Option<&str>) -> String {
    match model {
        Some(model) => format!("<p class=\"who agent\"><b>Agent</b> · {}</p>", esc(model)),
        None => "<p class=\"who agent\"><b>Agent</b></p>".to_string(),
    }
}

/// The `HH:MM` of a summary heading's time, as `2026-11-18T14:20:01Z` or `2026-11-18 14:20`
fn clock(at: &str) -> Option<&str> {
    let time = at.get(11..16)?;
    let bytes = time.as_bytes();
    let digits = [0, 1, 3, 4].iter().all(|pos| bytes[*pos].is_ascii_digit());
    (digits && bytes[2] == b':').then_some(time)
}

/// The lines `session::render` writes above the first turn, with the parser counters folded away
/// and the Jump to menu beside them
fn session_head(text: &str, jump: &str, links: &dyn Links) -> String {
    let mut fields = Vec::new();
    let mut counters = "";
    let mut rest = Vec::new();
    for line in text.lines().filter(|line| !line.starts_with("# ")) {
        if let Some(value) = line.strip_prefix("model: ") {
            fields.push(("Model", value));
        } else if let Some(value) = line.strip_prefix("cwd: ") {
            fields.push(("Folder", value));
        } else if let Some(value) = line.strip_prefix("branch: ") {
            fields.push(("Branch", value));
        } else if let Some(value) = line.strip_prefix("turns: ") {
            let (turns, more) = value.split_once(", ").unwrap_or((value, ""));
            fields.push(("Turns", turns));
            counters = more;
        } else {
            rest.push(line);
        }
    }

    let mut out = String::new();
    if !fields.is_empty() {
        out.push_str("<dl class=\"session-meta\">");
        for (label, value) in fields {
            let _ = write!(out, "<dt>{label}</dt><dd>{}</dd>", esc(value.trim()));
        }
        out.push_str("</dl>");
    }
    if !counters.is_empty() || !jump.is_empty() {
        out.push_str("<div class=\"session-bar\">");
        out.push_str(jump);
        if !counters.is_empty() {
            out.push_str(
                "<details class=\"counters\"><summary>details</summary><dl class=\"session-meta\">",
            );
            for counter in counters.split(", ") {
                let (name, value) = counter.split_once(": ").unwrap_or((counter, ""));
                let _ = write!(out, "<dt>{}</dt><dd>{}</dd>", esc(name), esc(value));
            }
            out.push_str("</dl></details>");
        }
        out.push_str("</div>");
    }
    let rest = rest.join("\n");
    if !rest.trim().is_empty() {
        let _ = write!(
            out,
            "<div class=\"md meta\">{}</div>",
            render::markdown(&rest, links)
        );
    }
    out
}

/// Folds a run of two or more tool calls into one closed card that still counts its errors
fn flush_run(run: &mut Vec<(Fold, String)>, out: &mut String) {
    let calls = run
        .iter()
        .filter(|(fold, _)| *fold != Fold::Thinking)
        .count();
    let errors = run.iter().filter(|(fold, _)| *fold == Fold::Error).count();
    let cards: String = run.drain(..).map(|(_, html)| html).collect();
    if calls < 2 {
        out.push_str(&cards);
        return;
    }

    let (class, error) = match errors {
        0 => ("", String::new()),
        1 => (" error", ", 1 error".to_string()),
        n => (" error", format!(", {n} errors")),
    };
    let _ = write!(
        out,
        "<details class=\"tools{class}\"><summary>{calls} tool calls{error}</summary>{cards}</details>"
    );
}

/// The first line of a prompt, short enough for the Jump to menu
fn prompt_line(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("(empty)");
    clip(line, JUMP_CHARS)
}

fn clip(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

/// A tool call or a thinking block, closed, with its tool name, main argument and line count
fn fold_html(label: &str, fold: Fold, text: &str) -> String {
    let parts = fenced(text);
    let lines: usize = parts.iter().map(|part| part.lines().count()).sum();
    let mut summary = esc(label);
    if let Some(arg) = parts.first().and_then(|input| main_arg(input)) {
        let _ = write!(summary, " · {}", esc(&arg));
    }
    let _ = write!(
        summary,
        " · {lines} line{}",
        if lines == 1 { "" } else { "s" }
    );
    let body = parts.iter().fold(String::new(), |mut body, part| {
        let _ = write!(body, "<pre>{}</pre>", esc(part));
        body
    });
    format!(
        "<details class=\"tool{}\"><summary>{summary}</summary>{body}</details>",
        if fold == Fold::Error { " error" } else { "" }
    )
}

/// The fenced blocks of a tool fold, or the whole text when it has none
fn fenced(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut open: Option<(String, String)> = None;
    for line in text.lines() {
        match &mut open {
            Some((fence, body)) => {
                if line.trim_end() == fence {
                    parts.push(mem::take(body).trim_end().to_string());
                    open = None;
                } else {
                    body.push_str(line);
                    body.push('\n');
                }
            }
            None if line.starts_with("```") => {
                let ticks = line.len() - line.trim_start_matches('`').len();
                open = Some(("`".repeat(ticks), String::new()));
            }
            None => {}
        }
    }
    if let Some((_, body)) = open {
        parts.push(body.trim_end().to_string());
    }
    if parts.is_empty() && !text.trim().is_empty() {
        parts.push(text.trim().to_string());
    }
    parts
}

/// The argument that says what a tool call did: a command, a pattern, a URL, a path, or the first
/// line, cut to one line that ends in `…` when there is more
fn main_arg(input: &str) -> Option<String> {
    let arg = match serde_json::from_str::<serde_json::Value>(input) {
        Ok(serde_json::Value::Object(map)) => ARG_KEYS
            .iter()
            .find_map(|key| map.get(*key).and_then(arg_text))
            .or_else(|| {
                map.get("todos")
                    .and_then(serde_json::Value::as_array)
                    .map(|todos| format!("{} todos", todos.len()))
            })?,
        // The session parser clips a long input in the middle, which leaves its JSON unparseable
        Err(_) if input.trim_start().starts_with('{') => {
            ARG_KEYS.iter().find_map(|key| clipped_string(input, key))?
        }
        _ => input.to_string(),
    };
    label_line(&patch_target(&arg).unwrap_or(arg))
}

/// The keys of a tool input that say what the call did, in the order a label prefers them
const ARG_KEYS: &[&str] = &[
    "command",
    "cmd",
    "pattern",
    "query",
    "url",
    "file_path",
    "filePath",
    "notebook_path",
    "path",
    "description",
    "prompt",
    "input",
];

/// A string, or a Codex argv where `bash -lc <script>` shows the script
fn arg_text(value: &serde_json::Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        return Some(text.to_string());
    }

    let argv: Vec<&str> = value
        .as_array()?
        .iter()
        .map(serde_json::Value::as_str)
        .collect::<Option<_>>()?;
    match argv.as_slice() {
        [.., flag, script] if matches!(*flag, "-c" | "-lc") => Some((*script).to_string()),
        [] => None,
        argv => Some(argv.join(" ")),
    }
}

/// The string value of `key` in JSON cut short, decoded up to its closing quote or the end
fn clipped_string(input: &str, key: &str) -> Option<String> {
    let (_, rest) = input.split_once(&format!("\"{key}\""))?;
    let rest = rest.trim_start().strip_prefix(':')?;
    let rest = rest.trim_start().strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('b' | 'f' | 'r') => {}
                Some('u') => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if let Some(c) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                        out.push(c);
                    }
                }
                Some(other) => out.push(other),
                None => break,
            },
            c => out.push(c),
        }
    }
    Some(out)
}

/// The file a Codex `apply_patch` changes, which says more than its `*** Begin Patch` line
fn patch_target(text: &str) -> Option<String> {
    if !text.starts_with("*** Begin Patch") {
        return None;
    }

    text.lines().find_map(|line| {
        ["*** Update File: ", "*** Add File: ", "*** Delete File: "]
            .iter()
            .find_map(|prefix| line.strip_prefix(prefix))
            .map(str::to_string)
    })
}

fn label_line(text: &str) -> Option<String> {
    let mut lines = text
        .lines()
        .map(str::trim)
        .skip_while(|line| line.is_empty());
    let first = lines.next()?;
    let mut label = clip(first, SUMMARY_CHARS);
    if lines.any(|line| !line.is_empty()) && !label.ends_with('…') {
        label.push('…');
    }
    Some(label)
}

fn turn_heading(line: &str) -> Option<Block> {
    match line.trim_end() {
        "## user" => return Some(Block::Turn("user", String::new())),
        "## assistant" => return Some(Block::Turn("assistant", String::new())),
        "### thinking" => {
            return Some(Block::Fold(
                "thinking".into(),
                Fold::Thinking,
                String::new(),
            ));
        }
        _ => {}
    }
    if let Some(at) = line.strip_prefix("## ").and_then(summary_time) {
        return Some(Block::Summary(at.to_string(), String::new()));
    }
    if let Some(name) = line.strip_prefix("### tool error: ") {
        return Some(Block::Fold(
            format!("tool error: {name}"),
            Fold::Error,
            String::new(),
        ));
    }
    line.strip_prefix("### tool: ")
        .map(|name| Block::Fold(format!("tool: {name}"), Fold::Tool, String::new()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serve::ui::note::note;
    use crate::serve::ui::tests::sample_note;
    use crate::serve::ui::{NoteView, Side, css};

    #[test]
    fn a_session_page_hides_the_update_marks() {
        let body = "# Fix\n\n## user\n\nfirst ask\n\n<!-- brain-updated: 2026-11-18T10:00:00Z -->\n\n## assistant\n\nok\n";
        let html = note(
            &sample_note("session", body),
            &NoteView::default(),
            &render::NoLinks,
            &Side::default(),
        )
        .0;
        assert!(html.contains("first ask") && html.contains("ok"), "{html}");
        assert!(!html.contains("brain-updated"), "{html}");
    }

    #[test]
    fn a_session_folds_tool_calls_and_lists_its_prompts() {
        let body = "# Fix\n\nmodel: claude-opus-5\n\n## user\n\nfirst ask\n\n## assistant\n\nok\n\n\
### tool: bash\n\n```\n{\"command\": \"cargo build\\nmore\"}\n```\n\n```\nline 1\nline 2\n```\n\n\
## user\n\nsecond ask\n\n## user\n\nthird ask\n";
        let html = note(
            &sample_note("session", body),
            &NoteView::default(),
            &render::NoLinks,
            &Side::default(),
        )
        .0;
        for want in [
            "<a href=\"#turn-1\" title=\"first ask\">first ask</a>",
            "<a href=\"#turn-3\" title=\"third ask\">third ask</a>",
            "<div class=\"turn user\" id=\"turn-2\"><p class=\"who sr\">User</p>",
            "<p class=\"who agent\"><b>Agent</b> · claude-opus-5</p>",
            "<details class=\"tool\"><summary>tool: bash · cargo build… · 3 lines</summary>",
            "<pre>line 1\nline 2</pre>",
        ] {
            assert!(html.contains(want), "{want}: {html}");
        }
        assert!(!html.contains("<details class=\"tool\" open"), "{html}");
        assert!(!html.contains("<details class=\"tools"), "{html}");
    }

    #[test]
    fn a_session_reads_as_a_chat_with_a_closed_jump_menu_and_no_rail() {
        let path = format!("/home/agent/{}/main.rs", "very-long-folder-name".repeat(12));
        let mut body = String::from("# Fix\n\nmodel: claude-opus-5\nturns: 5, records: 9\n\n");
        for at in 1..=5 {
            let _ = write!(
                body,
                "## user\n\nask {at}\n\n## assistant\n\nreply {at}a\n\n"
            );
            if at == 2 {
                body.push_str("### tool: Bash\n\n```\n{\"command\":\"ls\"}\n```\n\n");
                body.push_str("### tool: Read\n\n```\n{\"file_path\":\"/a.rs\"}\n```\n\n");
            }
            if at == 3 {
                body.push_str("## summary at 2026-11-18T14:20:01Z\n\nSummary:\n1. Fix it\n\n");
            }
            let _ = write!(body, "## assistant\n\nreply {at}b\n\n");
        }
        let _ = write!(body, "## user\n\nopen {path} please\n");
        let html = note(
            &sample_note("session", &body),
            &NoteView::default(),
            &render::NoLinks,
            &Side::default(),
        )
        .0;
        assert!(!html.contains("rail"), "{html}");
        assert_eq!(
            html.matches("<details class=\"jump\">").count(),
            1,
            "{html}"
        );
        assert!(
            !html.contains("<details class=\"jump\" open"),
            "the menu starts closed: {html}"
        );
        let menu = html
            .split("<ol class=\"jump-menu\">")
            .nth(1)
            .and_then(|rest| rest.split("</ol>").next())
            .unwrap();
        let links: Vec<&str> = menu
            .split("<a href=\"#")
            .skip(1)
            .map(|link| link.split('"').next().unwrap())
            .collect();
        assert_eq!(
            links,
            ["turn-1", "turn-2", "turn-3", "turn-4", "turn-5", "turn-6"]
        );
        for at in 1..=5 {
            assert!(menu.contains(&format!(">ask {at}</a>")), "{menu}");
            assert!(
                html.contains(&format!("<div class=\"turn user\" id=\"turn-{at}\">")),
                "{html}"
            );
        }
        assert!(menu.contains(&clip(&format!("open {path} please"), JUMP_CHARS)));
        assert!(
            html.contains("<div class=\"turn user\" id=\"turn-6\">"),
            "{html}"
        );
        assert_eq!(html.matches("<div class=\"turn assistant\">").count(), 10);
        // One agent line per run of agent turns, and the summary ends a run
        assert_eq!(
            html.matches("<p class=\"who agent\"><b>Agent</b> · claude-opus-5</p>")
                .count(),
            6,
            "{html}"
        );
        assert!(html.contains("<details class=\"tools\"><summary>2 tool calls</summary>"));
        assert!(
            html.contains("<b>Summary</b> at 14:20</p>"),
            "the summary keeps its own turn: {html}"
        );
        assert!(html.contains("<details class=\"counters\"><summary>details</summary>"));
        // A long path wraps in its bubble instead of scrolling the page sideways
        assert!(css().contains(".session { min-width: 0; overflow-wrap: anywhere; }"));
        assert!(css().contains(".turn.user pre { white-space: pre-wrap; }"));
    }

    #[test]
    fn a_session_head_is_labelled_and_a_run_of_tool_calls_folds_into_one() {
        let heredoc = format!(
            "{{\"command\":\"cat > home/.path <<'EOF'\\n#!/usr/bin/env bash\\n{}",
            "x".repeat(600)
        );
        let heredoc = format!("{heredoc}\n… 900 chars dropped …\nEOF\"}}");
        let body = format!(
            "# Fix\n\nmodel: claude-opus-5\ncwd: /home/agent/Projects/workbench\nbranch: main\n\
turns: 7, records: 229, unknown: 0, dropped: 166, truncated: 16\n\n## user\n\nask\n\n\
### tool: Bash\n\n```\n{{\"command\":\"ls -la\"}}\n```\n\n\
### tool: Read\n\n```\n{{\"file_path\":\"/src/main.rs\"}}\n```\n\n\
### tool error: Grep\n\n```\n{{\"pattern\":\"fn main\",\"path\":\"src\"}}\n```\n\n```\nno such dir\n```\n\n\
### tool: Bash\n\n```\n{heredoc}\n```\n\n\
### tool: WebFetch\n\n```\n{{\"url\":\"https://example.com\",\"prompt\":\"read\"}}\n```\n\n\
## assistant\n\ndone\n"
        );
        let html = note(
            &sample_note("session", &body),
            &NoteView::default(),
            &render::NoLinks,
            &Side::default(),
        )
        .0;
        for want in [
            "<dt>Model</dt><dd>claude-opus-5</dd>",
            "<dt>Folder</dt><dd>/home/agent/Projects/workbench</dd>",
            "<dt>Branch</dt><dd>main</dd>",
            "<dt>Turns</dt><dd>7</dd>",
            "<details class=\"counters\"><summary>details</summary><dl class=\"session-meta\"><dt>records</dt><dd>229</dd>",
            "<details class=\"tools error\"><summary>5 tool calls, 1 error</summary>",
            "tool: Bash · cat &gt; home/.path &lt;&lt;&#39;EOF&#39;… · ",
            "tool: Read · /src/main.rs · ",
            "tool error: Grep · fn main · ",
            "tool: WebFetch · https://example.com · ",
        ] {
            assert!(html.contains(want), "{want}: {html}");
        }
        assert!(!html.contains("<details class=\"counters\" open"), "{html}");
        assert!(!html.contains("<p>turns: "), "{html}");
        assert_eq!(html.matches("<details class=\"tools").count(), 1, "{html}");
        let summary = html.split("tool: Bash · cat").nth(1).unwrap();
        let summary = summary.split("</summary>").next().unwrap();
        assert!(!summary.contains("{&quot;command&quot;"), "{summary}");
    }

    #[test]
    fn tool_labels_name_what_each_kind_of_call_did() {
        for (input, want) in [
            (
                r#"{"command":"cat > a <<'EOF'\nx\nEOF"}"#,
                "cat > a <<'EOF'…",
            ),
            (r#"{"command":["bash","-lc","cargo build"]}"#, "cargo build"),
            (r#"{"cmd":"rg foo"}"#, "rg foo"),
            (r#"{"file_path":"/a.rs","old_string":"x"}"#, "/a.rs"),
            (r#"{"filePath":"/b.rs"}"#, "/b.rs"),
            (r#"{"pattern":"fn main","path":"src"}"#, "fn main"),
            (r#"{"query":"rust lints"}"#, "rust lints"),
            (
                r#"{"url":"https://x.dev","prompt":"read"}"#,
                "https://x.dev",
            ),
            (r#"{"todos":[{},{}]}"#, "2 todos"),
            (
                "*** Begin Patch\n*** Update File: src/ui.rs\n@@",
                "src/ui.rs",
            ),
            (
                "{\"command\":\"echo hi\n… 9 chars dropped …\nbye\"}",
                "echo hi…",
            ),
        ] {
            assert_eq!(main_arg(input).as_deref(), Some(want), "{input}");
        }
    }
}
