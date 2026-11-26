mod api;
mod auth;
mod pages;
mod server;
mod tools;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use ureq::http::Response as UreqResponse;

use crate::config::Config;
use crate::read::search::SearchResponse;
use crate::serve::http::remote::{http_agent, send};
use crate::store::db::Written;
use crate::{config, upkeep::ingest};

pub(super) struct Answer {
    pub(super) status: u16,
    pub(super) location: String,
    pub(super) cookie: String,
    pub(super) body: String,
}

pub(super) fn answer(mut response: UreqResponse<ureq::Body>) -> Answer {
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string()
    };
    let location = header("location");
    let cookie = header("set-cookie");
    Answer {
        status: response.status().as_u16(),
        location,
        cookie,
        body: response.body_mut().read_to_string().unwrap(),
    }
}

pub(super) struct Tree {
    pub(super) dir: tempfile::TempDir,
    pub(super) config: Config,
    pub(super) acl: PathBuf,
}

impl Tree {
    pub(super) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let notes = dir.path().join("webapp").join("md");
        let data = dir.path().join("data");
        fs::create_dir_all(&data).unwrap();
        write(
            &vault.join("projects/shop/public.md"),
            "---\ntitle: Public plan\nscope: project\nproject: shop\ntags: [shared]\n---\n\npublicword for shop. See [[hidden]].\n",
        );
        write(
            &vault.join("projects/tenor/other.md"),
            "---\ntitle: Tenor plan\nscope: project\nproject: tenor\n---\n\npublicword for tenor.\n",
        );
        write(
            &vault.join("global/rule.md"),
            "---\ntitle: Global rule\nscope: global\n---\n\npublicword for everyone.\n",
        );
        write(
            &notes.join("journal/hidden.md"),
            "---\ntitle: Hidden ledger\nscope: personal\n---\n\nsecretword is private. Also publicword. See [[shop/public]].\n",
        );
        write(
            &notes.join("investment/money.md"),
            "---\ntitle: Tax lots\nscope: finance\n---\n\nmoneyword sits here.\n",
        );
        let config = config::parse(&format!(
            r#"
            vault = "{vault}"
            data_dir = "{data}"
            [ui]
            remote_user_proxies = ["127.0.0.1"]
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
            "#,
            vault = vault.display(),
            notes = notes.display(),
            data = data.display(),
        ))
        .unwrap();
        ingest::run(&config).unwrap();
        let acl = dir.path().join("acl.toml");
        write_acl(
            &acl,
            r#"
            [client.agent]
            grants = [
              { scope = "global", perm = "read" },
              { scope = "project", project = "shop", perm = "write" },
            ]

            [client.owner]
            grants = [{ scope = "*", perm = "admin" }]

            [client.reader]
            grants = [{ scope = "global", perm = "read" }]

            [client.refused-probe]
            grants = [{ scope = "global", perm = "read" }]
            "#,
        );
        Self { dir, config, acl }
    }
}

pub(super) fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

pub(super) fn write_acl(path: &Path, content: &str) {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, content).unwrap();
    fs::rename(&tmp, path).unwrap();
}

pub(super) fn request(base: &str, token: Option<&str>, path: &str) -> (u16, String) {
    request_with(base, token, path, &[])
}

pub(super) fn request_with(
    base: &str,
    token: Option<&str>,
    path: &str,
    extra: &[(&str, &str)],
) -> (u16, String) {
    let agent = http_agent();
    let mut req = agent.get(format!("{base}{path}"));
    if let Some(token) = token {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    for (name, value) in extra {
        req = req.header(*name, *value);
    }
    let (status, body) = send(req).unwrap();
    (status, body)
}

pub(super) fn paths_of(body: &str) -> Vec<String> {
    let result: SearchResponse = serde_json::from_str(body).unwrap();
    let mut paths: Vec<_> = result.hits.into_iter().map(|hit| hit.path).collect();
    paths.sort();
    paths
}

pub(super) fn post(
    base: &str,
    token: Option<&str>,
    path: &str,
    body: &serde_json::Value,
) -> (u16, String) {
    let agent = http_agent();
    let mut req = agent
        .post(format!("{base}{path}"))
        .header("content-type", "application/json");
    if let Some(token) = token {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let payload = serde_json::to_vec(body).unwrap();
    let mut response = req.send(payload).unwrap();
    let status = response.status().as_u16();
    let text = response.body_mut().read_to_string().unwrap();
    (status, text)
}

pub(super) fn written(body: &str) -> Written {
    serde_json::from_str(body).unwrap()
}

pub(super) fn mcp(
    base: &str,
    token: Option<&str>,
    body: &serde_json::Value,
) -> (u16, serde_json::Value) {
    let agent = http_agent();
    let mut req = agent
        .post(format!("{base}/mcp"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-06-18");
    if let Some(token) = token {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let mut response = req.send(serde_json::to_vec(body).unwrap()).unwrap();
    let status = response.status().as_u16();
    let text = response.body_mut().read_to_string().unwrap();
    let json = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .find(|data| !data.is_empty())
        .unwrap_or(&text);
    (
        status,
        serde_json::from_str(json).unwrap_or(serde_json::Value::String(text.clone())),
    )
}

pub(super) fn call(
    base: &str,
    token: &str,
    tool: &str,
    args: &serde_json::Value,
) -> (bool, String) {
    let (status, body) = mcp(
        base,
        Some(token),
        &serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": tool, "arguments": args }
        }),
    );
    assert_eq!(status, 200, "{body}");
    let result = &body["result"];
    assert!(result.is_object(), "{body}");
    let text = result["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_string();
    (result["isError"].as_bool().unwrap_or(false), text)
}

pub(super) static REFUSED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Keeps each line `log_refused` writes, since a test cannot read the server's stderr
pub(super) fn note_refused(line: &str) {
    REFUSED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(line.to_string());
}

pub(super) fn upload(base: &str, token: Option<&str>, name: &str, body: Vec<u8>) -> (u16, String) {
    let mut req = http_agent()
        .post(format!("{base}/api/inbox"))
        .header("x-filename", name);
    if let Some(token) = token {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let mut response = req.send(body).unwrap();
    let status = response.status().as_u16();
    (status, response.body_mut().read_to_string().unwrap())
}

/// A notes source the owner edits from the UI, next to a vault it does not
pub(super) fn writable_tree() -> (tempfile::TempDir, Config, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let notes = dir.path().join("notes");
    let data = dir.path().join("data");
    fs::create_dir_all(&data).unwrap();
    write(
        &vault.join("global/rule.md"),
        "---\ntitle: Vault rule\nscope: global\n---\n\nvaultword\n",
    );
    write(
        &notes.join("journal/.template.md"),
        "---\ntitle: Daily {{date}}\n---\n\n## Tasks for {{title}}\n",
    );
    write(&notes.join("work/target.md"), "# Target\n\noldword here\n");
    write(
        &notes.join("work/linker.md"),
        "# Linker\n\nSee [[target]], [[target#Target|the target]] and [the file](target.md).\n",
    );
    write(
        &notes.join("far.md"),
        "# Far\n\nFar link [[work/target]].\n",
    );
    let config = config::parse(&format!(
        r#"
        vault = "{vault}"
        data_dir = "{data}"
        [ui]
        remote_user_proxies = ["127.0.0.1"]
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
        ui_writable = true
        "#,
        vault = vault.display(),
        notes = notes.display(),
        data = data.display(),
    ))
    .unwrap();
    ingest::run(&config).unwrap();
    let acl = dir.path().join("acl.toml");
    write_acl(
        &acl,
        r#"
        [client.owner]
        grants = [{ scope = "*", perm = "admin" }]

        [client.agent]
        grants = [
          { scope = ["global", "personal"], perm = "write" },
          { scope = "project", perm = "admin" },
        ]
        "#,
    );
    (dir, config, acl)
}

pub(super) fn post_with(
    base: &str,
    path: &str,
    extra: &[(&str, &str)],
    body: &serde_json::Value,
) -> (u16, String) {
    let mut req = http_agent()
        .post(format!("{base}{path}"))
        .header("content-type", "application/json");
    for (name, value) in extra {
        req = req.header(*name, *value);
    }
    let mut response = req.send(serde_json::to_vec(body).unwrap()).unwrap();
    let status = response.status().as_u16();
    (status, response.body_mut().read_to_string().unwrap())
}
