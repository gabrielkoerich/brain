use super::{Tree, call, mcp, request_with};
use crate::config::ToolGroup;
use crate::serve::http::spawn;
use crate::serve::{mcp, render, token};
use crate::store::db::Writer;

fn tool_names(base: &str, token: &str) -> Vec<String> {
    let (status, body) = mcp(
        base,
        Some(token),
        &serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    );
    assert_eq!(status, 200, "{body}");
    assert!(
        body["result"]["_meta"][mcp::GROUPS_META].is_array(),
        "{body}"
    );
    let mut names: Vec<String> = body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect();
    names.sort_unstable();
    names
}

#[test]
fn mcp_and_the_ui_read_the_same_operators() {
    let tree = Tree::new();
    let agent = token::add(&tree.config, "agent").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();
    let agent_user = [("remote-user", "agent")];
    let (status, body) = mcp(
        &base,
        Some(&agent),
        &serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    );
    assert_eq!(status, 200, "{body}");
    let search = body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "search")
        .unwrap();
    assert!(search.to_string().contains("task-todo:"), "{search}");

    for (query, want, left_out) in [
        (
            "tag:shared publicword",
            "vault/projects/shop/public.md",
            "vault/global/rule.md",
        ),
        (
            "-tag:shared publicword",
            "vault/global/rule.md",
            "vault/projects/shop/public.md",
        ),
    ] {
        let (failed, text) = call(
            &base,
            &agent,
            "search",
            &serde_json::json!({ "query": query }),
        );
        assert!(!failed, "{text}");
        assert!(text.contains(want), "{query}: {text}");
        assert!(!text.contains(left_out), "{query}: {text}");

        let encoded = render::encode(query);
        let (status, page) = request_with(&base, None, &format!("/ui?q={encoded}"), &agent_user);
        assert_eq!(status, 200, "{page}");
        assert!(page.contains(want), "{query}: {page}");
        assert!(!page.contains(left_out), "{query}: {page}");
    }

    let encoded = render::encode("tag:shared path:projects/ pub");
    let (status, dropdown) = request_with(
        &base,
        None,
        &format!("/ui/api/complete?q={encoded}"),
        &agent_user,
    );
    assert_eq!(status, 200, "{dropdown}");
    assert!(
        dropdown.contains("<span class=\"chip\" data-op=\"tag\">tag:shared</span>"),
        "{dropdown}"
    );
    assert!(dropdown.contains("data-op=\"path\""), "{dropdown}");
    assert!(dropdown.contains("projects/shop/public.md"), "{dropdown}");
    assert!(!dropdown.contains("Create note"), "{dropdown}");
}

#[test]
fn mcp_lists_tools_searches_writes_and_keeps_to_the_grants() {
    let tree = Tree::new();
    let agent = token::add(&tree.config, "agent").unwrap();
    let owner = token::add(&tree.config, "owner").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();
    let init = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "1.0" }
        }
    });

    let (status, body) = mcp(&base, None, &init);
    assert_eq!(status, 401, "{body}");
    let (status, body) = mcp(&base, Some("no-such-token"), &init);
    assert_eq!(status, 401, "{body}");
    let (status, body) = mcp(&base, Some(&agent), &init);
    assert_eq!(status, 200, "{body}");
    assert!(
        body["result"]["capabilities"]["tools"].is_object(),
        "{body}"
    );

    let (status, body) = mcp(
        &base,
        Some(&agent),
        &serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    );
    assert_eq!(status, 200, "{body}");
    let mut names: Vec<&str> = body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        vec![
            "context",
            "edit",
            "forget",
            "get",
            "handoff",
            "query",
            "related",
            "remember",
            "search",
            "session_review",
            "since",
            "task_add",
            "task_done",
            "tasks"
        ]
    );

    let (failed, text) = call(
        &base,
        &agent,
        "search",
        &serde_json::json!({ "query": "publicword" }),
    );
    assert!(!failed, "{text}");
    assert!(text.contains("vault/projects/shop/public.md"), "{text}");
    assert!(text.contains("\"snippet\""), "{text}");
    assert!(!text.contains("secretword"), "{text}");
    assert!(!text.contains("notes/"), "{text}");
    let hits: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
    let public_id = hits
        .iter()
        .find(|hit| hit["path"] == "vault/projects/shop/public.md")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (failed, text) = call(
        &base,
        &agent,
        "get",
        &serde_json::json!({ "id": public_id }),
    );
    assert!(!failed, "{text}");
    assert!(text.contains("publicword for shop"), "{text}");

    let (failed, text) = call(
        &base,
        &agent,
        "remember",
        &serde_json::json!({
            "name": "mcp-note",
            "body": "## Note\n\nmcpword from an agent\n",
            "type": "feedback",
            "project": "shop"
        }),
    );
    assert!(!failed, "{text}");
    assert!(text.contains("\"scope\":\"project\""), "{text}");
    let (failed, text) = call(
        &base,
        &agent,
        "search",
        &serde_json::json!({ "query": "mcpword" }),
    );
    assert!(!failed, "{text}");
    assert!(text.contains("mcp-note"), "{text}");

    let (failed, text) = call(
        &base,
        &agent,
        "remember",
        &serde_json::json!({ "name": "tenor-note", "body": "nope\n", "project": "tenor" }),
    );
    assert!(failed, "{text}");
    assert!(text.starts_with("forbidden"), "{text}");

    let (failed, text) = call(
        &base,
        &owner,
        "search",
        &serde_json::json!({ "query": "secretword" }),
    );
    assert!(!failed, "{text}");
    let hits: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
    let secret_id = hits[0]["id"].as_str().unwrap().to_string();
    assert!(secret_id.starts_with("personal:"), "{secret_id}");
    for tool in ["get", "related"] {
        let (failed, text) = call(&base, &agent, tool, &serde_json::json!({ "id": secret_id }));
        assert!(failed, "{tool} {text}");
        assert!(text.starts_with("forbidden"), "{tool} {text}");
        assert!(!text.contains("secretword"), "{tool} {text}");
    }
    let (failed, text) = call(
        &base,
        &agent,
        "search",
        &serde_json::json!({ "query": "publicword", "scope": "personal" }),
    );
    assert!(failed, "{text}");
    assert!(text.starts_with("forbidden"), "{text}");

    let (failed, text) = call(
        &base,
        &owner,
        "related",
        &serde_json::json!({ "id": public_id }),
    );
    assert!(!failed, "{text}");
    assert!(text.contains("notes/journal/hidden.md"), "{text}");
    let (failed, text) = call(
        &base,
        &agent,
        "related",
        &serde_json::json!({ "id": public_id }),
    );
    assert!(!failed, "{text}");
    assert!(text.contains("vault/global/rule.md"), "{text}");
    assert!(!text.contains("notes/"), "{text}");
    assert!(!text.contains("tenor"), "{text}");

    let (failed, text) = call(
        &base,
        &agent,
        "since",
        &serde_json::json!({ "since": "2000-01-01T00:00:00Z", "project": "shop" }),
    );
    assert!(!failed, "{text}");
    assert!(text.contains("mcp-note"), "{text}");
    assert!(text.contains("\"kind\":\"remember\""), "{text}");
    assert!(!text.contains("tenor"), "{text}");
    let (failed, text) = call(
        &base,
        &agent,
        "remember",
        &serde_json::json!({ "name": "mcp-later", "body": "later\n", "project": "shop" }),
    );
    assert!(!failed, "{text}");
    let (status, body) = mcp(
        &base,
        Some(&agent),
        &serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "since", "arguments": { "since": "2000-01-01T00:00:00Z", "limit": 1 } }
        }),
    );
    assert_eq!(status, 200, "{body}");
    let content = body["result"]["content"].as_array().unwrap();
    let kept: Vec<serde_json::Value> =
        serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(kept.len(), 1, "{body}");
    assert!(
        kept[0]["path"].as_str().unwrap().ends_with("mcp-later.md"),
        "{body}"
    );
    let note = content[1]["text"].as_str().unwrap();
    assert!(note.starts_with("1 older change left out"), "{note}");

    let (failed, text) = call(
        &base,
        &agent,
        "query",
        &serde_json::json!({ "text": "show: file, file.path\nlimit: 1000" }),
    );
    assert!(!failed, "{text}");
    assert!(text.contains("vault/projects/shop/public.md"), "{text}");
    assert!(!text.contains("Hidden ledger"), "{text}");
    let (failed, text) = call(
        &base,
        &agent,
        "query",
        &serde_json::json!({ "text": "where: (status = done" }),
    );
    assert!(failed, "{text}");
    assert!(text.starts_with("bad request: line 1"), "{text}");

    let (failed, text) = call(
        &base,
        &agent,
        "task_add",
        &serde_json::json!({ "target": "vault/projects/shop/public.md", "text": "mcp task", "due": "2000-01-01" }),
    );
    assert!(!failed, "{text}");
    let (failed, text) = call(
        &base,
        &agent,
        "tasks",
        &serde_json::json!({ "project": "shop" }),
    );
    assert!(!failed, "{text}");
    let groups: serde_json::Value = serde_json::from_str(&text).unwrap();
    let task = &groups["overdue"][0];
    assert_eq!(task["text"], "mcp task due:2000-01-01", "{text}");
    let (failed, text) = call(
        &base,
        &agent,
        "task_done",
        &serde_json::json!({ "path": task["path"], "line": task["line"], "hash": task["hash"] }),
    );
    assert!(!failed, "{text}");
    assert!(text.contains("\"done\":true"), "{text}");
    let (failed, text) = call(
        &base,
        &agent,
        "task_add",
        &serde_json::json!({ "target": "notes/journal/hidden.md", "text": "sneak in" }),
    );
    assert!(failed, "{text}");
    assert!(text.starts_with("forbidden"), "{text}");

    let (failed, text) = call(
        &base,
        &agent,
        "context",
        &serde_json::json!({ "project": "shop" }),
    );
    assert!(!failed, "{text}");
}

#[test]
fn the_default_lists_every_tool_to_the_owner_and_hides_the_owner_tools_from_others() {
    let tree = Tree::new();
    let agent = token::add(&tree.config, "agent").unwrap();
    let owner = token::add(&tree.config, "owner").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();

    let mut server_tools: Vec<String> = mcp::CORE_TOOLS
        .iter()
        .chain(
            mcp::GROUPS
                .iter()
                .filter(|(group, _)| *group != ToolGroup::Code)
                .flat_map(|(_, tools)| tools.iter()),
        )
        .map(|name| (*name).to_string())
        .collect();
    server_tools.sort_unstable();
    assert_eq!(server_tools.len(), 16, "{server_tools:?}");
    assert_eq!(tool_names(&base, &owner), server_tools);
    let offered = tool_names(&base, &agent);
    for name in ["daily_append", "note_create"] {
        assert!(!offered.iter().any(|tool| tool == name), "{offered:?}");
    }
    assert_eq!(offered.len(), 14, "{offered:?}");

    // Hidden is not off: a call still runs and the grants refuse it
    let (failed, text) = call(
        &base,
        &agent,
        "daily_append",
        &serde_json::json!({ "text": "- x" }),
    );
    assert!(failed, "{text}");
    assert!(text.starts_with("forbidden"), "{text}");
}

#[test]
fn a_group_turned_off_is_not_listed_and_its_tools_are_unknown() {
    let mut tree = Tree::new();
    tree.config.mcp.tools = vec![ToolGroup::Query];
    let owner = token::add(&tree.config, "owner").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();

    let mut want: Vec<String> = mcp::CORE_TOOLS
        .iter()
        .chain(&["query"])
        .map(|name| (*name).to_string())
        .collect();
    want.sort_unstable();
    assert_eq!(tool_names(&base, &owner), want);

    for (tool, args) in [
        ("tasks", serde_json::json!({})),
        ("daily_append", serde_json::json!({ "text": "- x" })),
    ] {
        let (status, body) = mcp(
            &base,
            Some(&owner),
            &serde_json::json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": { "name": tool, "arguments": args }
            }),
        );
        assert_eq!(status, 200, "{body}");
        assert!(body.get("result").is_none(), "{tool}: {body}");
        assert_eq!(body["error"]["message"], "tool not found", "{tool}: {body}");
    }
    let (status, body) = mcp(
        &base,
        Some(&owner),
        &serde_json::json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": { "name": "no_such_tool", "arguments": {} }
        }),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["error"]["message"], "tool not found", "{body}");
    let (failed, text) = call(
        &base,
        &owner,
        "query",
        &serde_json::json!({ "text": "limit: 1" }),
    );
    assert!(!failed, "{text}");
}

#[test]
fn task_add_creates_only_a_project_todo_and_only_under_a_grant() {
    let tree = Tree::new();
    let agent = token::add(&tree.config, "agent").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();
    let add = |target: &str| {
        call(
            &base,
            &agent,
            "task_add",
            &serde_json::json!({ "target": target, "text": "firstword" }),
        )
    };

    let (failed, text) = add("vault/projects/shop/todo.md");
    assert!(!failed, "{text}");
    for (tool, args) in [
        ("tasks", serde_json::json!({ "project": "shop" })),
        ("search", serde_json::json!({ "query": "firstword" })),
        (
            "since",
            serde_json::json!({ "since": "2000-01-01T00:00:00Z", "project": "shop" }),
        ),
    ] {
        let (failed, text) = call(&base, &agent, tool, &args);
        assert!(!failed, "{tool}: {text}");
        assert!(
            text.contains("vault/projects/shop/todo.md"),
            "{tool}: {text}"
        );
    }

    let (failed, text) = add("vault/projects/shop/tood.md");
    assert!(failed, "{text}");
    assert_eq!(
        text,
        "not found: no doc vault/projects/shop/tood.md, a missing note is created only at vault/projects/shop/todo.md"
    );
    let (failed, text) = add("vault/projects/no-grant/todo.md");
    assert!(failed, "{text}");
    assert_eq!(text, "forbidden: outside this token's grants");
}
