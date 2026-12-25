use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use serde_json::Value;

use super::{Options, Report, export};
use crate::config::{self, Config};

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn session(id: &str, project: &str, created: &str, turns: &str) -> String {
    format!(
        "---\nname: {id}\ntitle: \"{id}\"\ntype: session\nscope: project\nproject: {project}\nstatus: active\nsource: \"claude:session/{id}\"\nagent: claude\ncreated: \"{created}\"\n---\n\n# {id}\n\nmodel: m\ncwd: /w\nbranch: main\nturns: 2, records: 2\n{turns}"
    )
}

/// A vault, a personal notes source with a finance folder, a personal stream and two agent sessions
fn tree(root: &Path) -> Config {
    let vault = root.join("vault");
    let notes = root.join("notes");
    let data = root.join("data");
    write(
        &vault.join("projects/shop/memory/cart.md"),
        "---\nname: cart\ntitle: Cart totals\nscope: project\nproject: shop\ncreated: \"2026-10-01T00:00:00Z\"\n---\n\nTotals round half up.\n",
    );
    write(
        &vault.join("global/token.md"),
        "---\nname: token\nscope: global\ncreated: \"2026-10-02T00:00:00Z\"\n---\n\nThe key is ghp_abcdefghijklmnopqrstuvwxyz0123456789 here.\n",
    );
    write(
        &vault.join("personal/health.md"),
        "---\nname: health\nscope: personal\n---\n\nPRIVATE-HEALTH\n",
    );
    write(
        &vault.join("global/old.md"),
        "---\nname: old\nscope: global\nstatus: superseded\n---\n\nOLD-RULE\n",
    );
    write(
        &vault.join("projects/shop/reviews/claude-a.md"),
        "---\nname: review-claude-a\ntype: session-review\nscope: project\nproject: shop\n---\n\nAN-OPINION\n",
    );
    write(
        &vault.join("journal/2026-10-03.md"),
        "---\nname: day\nscope: global\n---\n\nDAILY-NOTE\n",
    );
    write(
        &vault.join("log/2026-10-04.md"),
        "---\nname: log\nscope: global\n---\n\nEXTRA-DAILY\n",
    );
    write(&notes.join("plans/trip.md"), "# Trip\n\nPERSONAL-PLAN\n");
    write(
        &notes.join("investment/holdings.md"),
        "# Holdings\n\nFINANCE-NOTE\n",
    );
    write(
        &data.join("raw/screen/2026-10/s1.md"),
        &session(
            "s1",
            "none",
            "2026-10-01T00:00:00Z",
            "\n## user\n\nSCREEN-TEXT\n\n## assistant\n\nok\n",
        ),
    );
    write(
        &data.join("raw/claude/2026-10/a.md"),
        &session(
            "a",
            "shop",
            "2026-10-04T00:00:00Z",
            "\n## user\n\nFix the cart total\n\n## assistant\n\nLooking at it.\n\n### thinking\n\nSECRET-THOUGHT\n\n### tool: Bash\n\n```\ncargo test\n```\n\n```\nok\n```\n\n## assistant\n\nFixed it.\n",
        ),
    );
    write(
        &data.join("raw/claude/2026-11/b.md"),
        &session(
            "b",
            "shop",
            "2026-11-01T00:00:00Z",
            "\n## user\n\nAdd a test\n\n## assistant\n\nAdded.\n",
        ),
    );
    let text = format!(
        r#"
vault = "{vault}"
data_dir = "{data}"
[[sources]]
name = "vault"
path = "{vault}"
glob = "**/*.md"
scope = "global"
read_only = false
[[sources]]
name = "notes"
path = "{notes}"
glob = "**/*.md"
scope = "personal"
read_only = true
[[sources.scope_rules]]
glob = "investment/**"
scope = "finance"
[daily]
folder = "vault/journal"
extra_folders = ["vault/log"]
[[session_agents]]
name = "screen"
scope = "personal"
"#,
        vault = vault.display(),
        data = data.display(),
        notes = notes.display(),
    );
    config::parse(&text).unwrap()
}

fn read_jsonl(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn export_keeps_agent_work_and_leaves_private_rows_out() {
    let dir = tempfile::tempdir().unwrap();
    let config = tree(dir.path());
    let out = dir.path().join("out");
    let opts = Options {
        out: out.clone(),
        valid_percent: 10,
        max_bytes: 4000,
        skip_projects: Vec::new(),
    };
    let report = export(&config, &opts).unwrap();
    assert_eq!(
        report,
        Report {
            train: 3,
            valid: 1,
            sessions: 2,
            notes: 2,
            skipped_private: 3,
            skipped_stream: 1,
            skipped_daily: 2,
            skipped_inactive: 1,
            skipped_review: 1,
            skipped_project: 0,
            redacted: 1,
        },
        "two sessions and two notes leave, everything private, streamed, daily or superseded stays"
    );

    let train = fs::read_to_string(out.join("train.jsonl")).unwrap();
    let valid = fs::read_to_string(out.join("valid.jsonl")).unwrap();
    let all = format!("{train}{valid}");
    for kept_out in [
        "PRIVATE-HEALTH",
        "PERSONAL-PLAN",
        "FINANCE-NOTE",
        "SCREEN-TEXT",
        "OLD-RULE",
        "DAILY-NOTE",
        "EXTRA-DAILY",
        "SECRET-THOUGHT",
        "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
    ] {
        assert!(!all.contains(kept_out), "{kept_out} must not be exported");
    }

    let valid = read_jsonl(&out.join("valid.jsonl"));
    assert_eq!(
        valid[0]["messages"][1]["content"], "Add a test",
        "the newest doc is the held-out one"
    );

    let session = read_jsonl(&out.join("train.jsonl"))
        .into_iter()
        .find(|example| example["messages"][1]["content"] == "Fix the cart total")
        .expect("session a is in train");
    let messages = session["messages"].as_array().unwrap();
    let roles: Vec<&str> = messages
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        ["system", "user", "assistant", "tool", "assistant"],
        "a tool call is its own assistant message, followed by its output"
    );
    assert_eq!(
        messages[0]["content"],
        "You are a coding agent working in the shop project."
    );
    assert_eq!(messages[2]["content"], "Looking at it.");
    assert_eq!(
        messages[2]["tool_calls"][0]["function"],
        serde_json::json!({"name": "Bash", "arguments": {"input": "cargo test"}}),
        "an input that is not a JSON object goes under input"
    );
    assert_eq!(messages[3]["content"], "ok");
    assert_eq!(messages[4]["content"], "Fixed it.");
}

#[test]
fn a_long_session_splits_into_windows_that_start_on_a_user_turn() {
    let dir = tempfile::tempdir().unwrap();
    let config = tree(dir.path());
    let filler = "x".repeat(300);
    let mut long = String::new();
    for i in 0..6 {
        write!(
            long,
            "\n## user\n\nask {i} {filler}\n\n## assistant\n\nanswer {i}\n"
        )
        .unwrap();
    }

    write(
        &config.raw_dir().join("claude/2026-12/long.md"),
        &session("long", "shop", "2026-12-01T00:00:00Z", &long),
    );
    let out = dir.path().join("out");
    let opts = Options {
        out: out.clone(),
        valid_percent: 10,
        max_bytes: 700,
        skip_projects: Vec::new(),
    };
    export(&config, &opts).unwrap();
    let windows: Vec<Value> = read_jsonl(&out.join("valid.jsonl"));
    assert_eq!(
        windows.len(),
        3,
        "two turns of about 320 bytes fit under 700"
    );
    for window in &windows {
        let messages = window["messages"].as_array().unwrap();
        assert_eq!(messages[1]["role"], "user", "a window opens on a user turn");
        assert_eq!(
            messages.last().unwrap()["role"],
            "assistant",
            "a window closes on an assistant turn"
        );
    }
}

#[test]
fn an_example_stays_near_max_bytes_and_keeps_no_thinking() {
    let dir = tempfile::tempdir().unwrap();
    let config = tree(dir.path());
    let tool = format!(
        "### tool: Bash\n\n```\n{{\"command\":\"ls\"}}\n```\n\n```\n{}\n```\n",
        "y".repeat(2000)
    );
    let mut turns = String::from("\n## user\n\nDo it\n\n### thinking\n\nUSER-THOUGHT\n");
    for _ in 0..20 {
        write!(turns, "\n## assistant\n\nStep.\n\n{tool}").unwrap();
    }

    write(
        &config.raw_dir().join("claude/2026-12/big.md"),
        &session("big", "shop", "2026-12-01T00:00:00Z", &turns),
    );
    let out = dir.path().join("out");
    let opts = Options {
        out: out.clone(),
        valid_percent: 10,
        max_bytes: 4000,
        skip_projects: Vec::new(),
    };
    export(&config, &opts).unwrap();
    let examples = read_jsonl(&out.join("valid.jsonl"));
    assert!(examples.len() > 1, "twenty tool calls outrun one window");
    for example in &examples {
        let messages = example["messages"].as_array().unwrap();
        assert_eq!(
            messages[1]["content"], "Do it",
            "every window opens on the request, without its thinking"
        );
        let size: usize = messages[1..].iter().map(|m| m.to_string().len()).sum();
        assert!(
            size <= 5000,
            "a window stays near max_bytes, not {size} bytes"
        );
        assert_eq!(
            messages[2]["tool_calls"][0]["function"]["arguments"],
            serde_json::json!({"command": "ls"}),
            "a JSON object input keeps its keys"
        );
        let tool = messages.iter().find(|m| m["role"] == "tool").unwrap();
        assert!(
            tool["content"].as_str().unwrap().len() <= 1500,
            "a tool output is clipped"
        );
    }
}

#[test]
fn a_skipped_project_leaves_its_sessions_and_notes_out() {
    let dir = tempfile::tempdir().unwrap();
    let config = tree(dir.path());
    let out = dir.path().join("out");
    let opts = Options {
        out: out.clone(),
        valid_percent: 10,
        max_bytes: 4000,
        skip_projects: vec!["shop".to_string()],
    };
    let report = export(&config, &opts).unwrap();
    assert_eq!(
        (report.sessions, report.notes, report.skipped_project),
        (0, 1, 3),
        "both shop sessions and the shop note stay out"
    );
    let all = fs::read_to_string(out.join("train.jsonl")).unwrap();
    assert!(!all.contains("shop"), "no shop text is exported");
}

#[test]
fn a_secret_named_by_its_key_in_tool_arguments_is_redacted() {
    let dir = tempfile::tempdir().unwrap();
    let config = tree(dir.path());
    let call = "\n## user\n\nSet it\n\n## assistant\n\n### tool: Write\n\n```\n{\"path\":\"cfg.toml\",\"password\":\"Zq8vLm2Rt5Wx9Kp3Hd7N\"}\n```\n\n```\ndone\n```\n\n## assistant\n\nSet.\n";
    write(
        &config.raw_dir().join("claude/2026-12/secret.md"),
        &session("secret", "shop", "2026-12-01T00:00:00Z", call),
    );
    let out = dir.path().join("out");
    let opts = Options {
        out: out.clone(),
        valid_percent: 10,
        max_bytes: 4000,
        skip_projects: Vec::new(),
    };
    export(&config, &opts).unwrap();
    let valid = fs::read_to_string(out.join("valid.jsonl")).unwrap();
    assert!(
        !valid.contains("Zq8vLm2Rt5Wx9Kp3Hd7N"),
        "a password value in tool arguments is redacted: {valid}"
    );
    assert!(valid.contains("cfg.toml"), "the rest of the arguments stay");
}
