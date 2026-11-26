//! Simple mode: a server with no acl file gives every valid token the owner's access

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use brain::config::Config;
use brain::store::db::Writer;
use brain::vault::session::CLIENT_HEADER;
use brain::{
    config,
    serve::{http, token},
    upkeep::ingest,
};
use serde_json::{Value, json};

/// How long a reload or a start may take before the test fails
const WAIT: Duration = Duration::from_secs(30);

struct Tree {
    _dir: tempfile::TempDir,
    root: PathBuf,
    config_path: PathBuf,
    config: Config,
}

impl Tree {
    /// `proxies` is the `[ui] remote_user_proxies` line, empty for none
    fn new(proxies: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let vault = root.join("vault");
        let notes = root.join("notes");
        let data = root.join("data");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        write(
            &vault.join("global/rule.md"),
            "---\ntitle: Rule\nscope: global\n---\n\nglobalword here.\n",
        );
        write(
            &vault.join("projects/shop/plan.md"),
            "---\ntitle: Plan\nscope: project\nproject: shop\n---\n\nprojectword here.\n",
        );
        write(
            &notes.join("journal/day.md"),
            "---\ntitle: Day\nscope: personal\n---\n\npersonalword here.\n",
        );
        write(
            &notes.join("money/lots.md"),
            "---\ntitle: Lots\nscope: finance\n---\n\nfinanceword here.\n",
        );
        let config_path = root.join("brain.toml");
        fs::write(
            &config_path,
            format!(
                r#"vault = "{vault}"
data_dir = "{data}"

[ui]
{proxies}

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

[nightly]
decay = "off"
consolidate = "off"
"#,
                vault = vault.display(),
                notes = notes.display(),
                data = data.display(),
            ),
        )
        .unwrap();
        let config = config::load(&config_path).unwrap();
        ingest::run(&config).unwrap();
        Self {
            _dir: dir,
            root,
            config_path,
            config,
        }
    }

    fn acl(&self) -> PathBuf {
        self.root.join("acl.toml")
    }

    fn serve(&self) -> http::Server {
        let writer = Writer::open(&self.config).unwrap();
        http::spawn(
            self.config.clone(),
            writer,
            &self.acl(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap()
    }
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, content).unwrap();
    fs::rename(&tmp, path).unwrap();
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .into()
}

/// In `headers`, sends the request as a browser or `curl` does, without brain's client mark
const NO_MARK: (&str, &str) = ("no-mark", "");

/// The headers to send. A request with no token carries the client mark, as brain's CLI sends it
fn sent<'a>(token: Option<&str>, headers: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut out: Vec<_> = headers
        .iter()
        .copied()
        .filter(|header| *header != NO_MARK)
        .collect();
    if token.is_none() && !headers.contains(&NO_MARK) {
        out.push((CLIENT_HEADER, "test"));
    }
    out
}

fn get(base: &str, token: Option<&str>, path: &str, headers: &[(&str, &str)]) -> (u16, String) {
    let mut req = agent().get(format!("{base}{path}"));
    if let Some(token) = token {
        req = req.header("authorization", &format!("Bearer {token}"));
    }
    for (name, value) in sent(token, headers) {
        req = req.header(name, value);
    }
    let mut response = req.call().unwrap();
    (
        response.status().as_u16(),
        response.body_mut().read_to_string().unwrap_or_default(),
    )
}

fn post(base: &str, token: Option<&str>, path: &str, body: &Value) -> (u16, String) {
    post_with(base, token, path, body, &[])
}

fn post_with(
    base: &str,
    token: Option<&str>,
    path: &str,
    body: &Value,
    headers: &[(&str, &str)],
) -> (u16, String) {
    let mut req = agent().post(format!("{base}{path}"));
    if let Some(token) = token {
        req = req.header("authorization", &format!("Bearer {token}"));
    }
    for (name, value) in sent(token, headers) {
        req = req.header(name, value);
    }
    let mut response = req.send_json(body).unwrap();
    (
        response.status().as_u16(),
        response.body_mut().read_to_string().unwrap_or_default(),
    )
}

fn search(base: &str, token: &str, query: &str) -> (u16, String) {
    get(base, Some(token), &format!("/api/search?q={query}"), &[])
}

fn simple_mode(base: &str) -> bool {
    let (status, body) = get(base, None, "/health", &[]);
    assert_eq!(status, 200, "{body}");
    let health: Value = serde_json::from_str(&body).unwrap();
    health["access"] == "simple"
}

/// Polls `check` until it holds, failing the test past `WAIT`
fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !check() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn with_no_acl_file_any_token_reads_and_writes_everything_and_no_token_gets_401() {
    let tree = Tree::new("");
    let token = token::add(&tree.config, "owner").unwrap();
    let server = tree.serve();
    let base = server.base();
    assert!(simple_mode(&base));

    for (word, path) in [
        ("globalword", "vault/global/rule.md"),
        ("projectword", "vault/projects/shop/plan.md"),
        ("personalword", "notes/journal/day.md"),
        ("financeword", "notes/money/lots.md"),
    ] {
        let (status, body) = search(&base, &token, word);
        assert_eq!(status, 200, "{word}: {body}");
        assert!(body.contains(path), "{word}: {body}");
    }

    let (status, body) = post(
        &base,
        Some(&token),
        "/api/remember",
        &json!({
            "name": "simple-note",
            "body": "rememberedword here.",
            "scope": "global",
            "agent": "test",
            "session": "s1",
            "idempotency_key": "k1",
        }),
    );
    assert_eq!(status, 200, "{body}");
    wait_for("the remembered note in search", || {
        search(&base, &token, "rememberedword")
            .1
            .contains("simple-note")
    });

    let (status, body) = post(
        &base,
        Some(&token),
        "/api/admin/lint",
        &json!({ "today": 0 }),
    );
    assert_eq!(status, 200, "{body}");

    for path in ["/api/search?q=globalword", "/api/whoami"] {
        let (status, body) = get(&base, None, path, &[]);
        assert_eq!(status, 401, "{path}: {body}");
    }

    let (status, body) = post(&base, None, "/api/admin/lint", &json!({ "today": 0 }));
    assert_eq!(status, 401, "{body}");
    let (status, body) = get(
        &base,
        Some("brain_not_a_token"),
        "/api/search?q=globalword",
        &[],
    );
    assert_eq!(status, 401, "{body}");
}

#[test]
fn an_acl_file_that_appears_takes_effect_and_one_that_disappears_keeps_its_grants() {
    let tree = Tree::new("");
    let owner = token::add(&tree.config, "owner").unwrap();
    let agent = token::add(&tree.config, "agent").unwrap();
    let server = tree.serve();
    let base = server.base();
    let (status, body) = search(&base, &agent, "personalword");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("notes/journal/day.md"), "{body}");

    write(
        &tree.acl(),
        "[client.owner]\ngrants = [{ scope = \"*\", perm = \"admin\" }]\n",
    );
    // The file does not list agent, so its token names a client with no grants
    wait_for("the new acl file to refuse agent", || {
        search(&base, &agent, "personalword").0 == 401
    });
    assert!(!simple_mode(&base));
    let (status, body) = search(&base, &owner, "personalword");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("notes/journal/day.md"), "{body}");

    fs::remove_file(tree.acl()).unwrap();
    // The watcher polls every 200 ms, so a few rounds pass here
    thread::sleep(Duration::from_secs(1));
    let (status, body) = search(&base, &agent, "personalword");
    assert_eq!(status, 401, "{body}");
    assert!(!simple_mode(&base));
    let (status, body) = search(&base, &owner, "personalword");
    assert_eq!(status, 200, "{body}");
}

#[test]
fn an_acl_file_that_appears_and_does_not_parse_refuses_every_token() {
    let tree = Tree::new("");
    let owner = token::add(&tree.config, "owner").unwrap();
    let server = tree.serve();
    let base = server.base();
    assert_eq!(search(&base, &owner, "globalword").0, 200);

    write(&tree.acl(), "this is not toml {{{");
    wait_for("the broken acl file to refuse owner", || {
        search(&base, &owner, "globalword").0 == 401
    });
    assert!(!simple_mode(&base));
}

#[test]
fn remote_user_gets_owner_access_only_from_a_listed_proxy() {
    let headers = [("remote-user", "anyone")];

    let trusted = Tree::new("remote_user_proxies = [\"127.0.0.1\"]");
    let server = trusted.serve();
    let (status, body) = get(&server.base(), None, "/ui/capture", &headers);
    assert_eq!(status, 200, "{body}");
    drop(server);

    let untrusted = Tree::new("");
    let server = untrusted.serve();
    let (status, body) = get(&server.base(), None, "/ui/capture", &headers);
    assert_eq!(status, 401, "{body}");
}

const TRUST_LOOPBACK: &str = "[server]\ntrusted_networks = [\"127.0.0.0/8\"]";
/// The test client is the listed proxy, and a tailnet's addresses are the trusted network
const TRUST_TAILNET_BEHIND_PROXY: &str = "remote_user_proxies = [\"127.0.0.1\"]\n[server]\ntrusted_networks = [\"100.64.0.0/10\"]\nhosts = [\"brain.example.com\"]";

fn whoami(base: &str, token: Option<&str>, headers: &[(&str, &str)]) -> (u16, String) {
    let (status, body) = get(base, token, "/api/whoami", headers);
    let client = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|who| who["client"].as_str().map(str::to_string))
        .unwrap_or_default();
    (status, client)
}

fn token_field(base: &str, headers: &[(&str, &str)]) -> String {
    let (status, body) = get(base, None, "/health", headers);
    assert_eq!(status, 200, "{body}");
    let health: Value = serde_json::from_str(&body).unwrap();
    health["token"].as_str().unwrap_or_default().to_string()
}

#[test]
fn a_caller_from_a_trusted_network_needs_no_token_and_has_the_owners_access() {
    let tree = Tree::new(TRUST_LOOPBACK);
    let server = tree.serve();
    let base = server.base();
    assert!(simple_mode(&base));
    assert_eq!(token_field(&base, &[]), "optional");
    assert_eq!(whoami(&base, None, &[]), (200, "net:127.0.0.1".to_string()));

    for (word, path) in [
        ("globalword", "vault/global/rule.md"),
        ("personalword", "notes/journal/day.md"),
        ("financeword", "notes/money/lots.md"),
    ] {
        let (status, body) = get(&base, None, &format!("/api/search?q={word}"), &[]);
        assert_eq!(status, 200, "{word}: {body}");
        assert!(body.contains(path), "{word}: {body}");
    }

    let (status, body) = post(
        &base,
        None,
        "/api/remember",
        &json!({
            "name": "trusted-note",
            "body": "trustedword here.",
            "scope": "global",
            "agent": "test",
            "session": "s1",
            "idempotency_key": "k1",
        }),
    );
    assert_eq!(status, 200, "{body}");
    wait_for("the remembered note in search", || {
        get(&base, None, "/api/search?q=trustedword", &[])
            .1
            .contains("trusted-note")
    });
    let (status, body) = post(&base, None, "/api/admin/lint", &json!({ "today": 0 }));
    assert_eq!(status, 200, "{body}");
    // MCP takes the caller too: a 401 here would be the bridge's every call
    let (status, body) = post(
        &base,
        None,
        "/mcp",
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }),
    );
    assert_ne!(status, 401, "{body}");

    // A token that is sent is checked as ever, and never replaced by the network's trust
    let (status, _) = whoami(&base, Some("brain_not_a_token"), &[]);
    assert_eq!(status, 401);
    let (status, body) = get(
        &base,
        Some("brain_not_a_token"),
        "/api/search?q=globalword",
        &[],
    );
    assert_eq!(status, 401, "{body}");
    let token = token::add(&tree.config, "laptop").unwrap();
    assert_eq!(
        whoami(&base, Some(&token), &[]),
        (200, "laptop".to_string())
    );

    // The web UI keeps its own login
    let (status, body) = get(&base, None, "/ui/capture", &[]);
    assert_eq!(status, 401, "{body}");
}

#[test]
fn with_an_acl_file_a_trusted_network_still_needs_a_token() {
    let tree = Tree::new(TRUST_LOOPBACK);
    write(
        &tree.acl(),
        "[client.owner]\ngrants = [{ scope = \"*\", perm = \"admin\" }]\n",
    );
    let owner = token::add(&tree.config, "owner").unwrap();
    let server = tree.serve();
    let base = server.base();
    assert!(!simple_mode(&base));
    assert_eq!(token_field(&base, &[]), "required");
    assert_eq!(whoami(&base, None, &[]).0, 401);
    let (status, body) = get(&base, None, "/api/search?q=globalword", &[]);
    assert_eq!(status, 401, "{body}");
    assert_eq!(whoami(&base, Some(&owner), &[]), (200, "owner".to_string()));
}

#[test]
fn an_acl_file_that_appears_ends_the_trust_of_a_network() {
    let tree = Tree::new(TRUST_LOOPBACK);
    let server = tree.serve();
    let base = server.base();
    assert_eq!(whoami(&base, None, &[]).0, 200);

    write(
        &tree.acl(),
        "[client.owner]\ngrants = [{ scope = \"*\", perm = \"admin\" }]\n",
    );
    wait_for("the new acl file to ask for a token", || {
        whoami(&base, None, &[]).0 == 401
    });
    assert_eq!(token_field(&base, &[]), "required");
}

#[test]
fn behind_a_listed_proxy_the_client_is_the_last_forwarded_address_and_never_the_first() {
    let tree = Tree::new(TRUST_TAILNET_BEHIND_PROXY);
    let server = tree.serve();
    let base = server.base();
    let forwarded = |value: &'static str| {
        [
            ("x-forwarded-for", value),
            ("x-forwarded-host", "brain.example.com"),
        ]
    };

    for inside in [
        "100.101.102.103",
        "203.0.113.9, 100.101.102.103",
        // A second listed proxy in the chain is skipped
        "100.101.102.103, 127.0.0.1",
        " 100.101.102.103 ",
    ] {
        assert_eq!(
            whoami(&base, None, &forwarded(inside)),
            (200, "net:100.101.102.103".to_string()),
            "{inside}"
        );
        assert_eq!(
            token_field(&base, &forwarded(inside)),
            "optional",
            "{inside}"
        );
    }

    for outside in [
        "203.0.113.9",
        // The first entry is what the client sent, and the proxy appended the real one
        "100.101.102.103, 203.0.113.9",
        "100.101.102.103, 100.101.102.104, 203.0.113.9",
        "",
        "unknown",
        "100.101.102.103, unknown",
        "100.101.102.103:4711",
        "127.0.0.1",
    ] {
        assert_eq!(whoami(&base, None, &forwarded(outside)).0, 401, "{outside}");
        assert_eq!(
            token_field(&base, &forwarded(outside)),
            "required",
            "{outside}"
        );
        let (status, body) = get(&base, None, "/api/search?q=globalword", &forwarded(outside));
        assert_eq!(status, 401, "{outside}: {body}");
    }

    // The proxy's own address is no client: with no forwarded address a token is needed
    assert_eq!(whoami(&base, None, &[]).0, 401);
    assert_eq!(token_field(&base, &[]), "required");
}

#[test]
fn a_forwarded_address_from_a_peer_that_is_not_a_listed_proxy_is_never_read() {
    let inside = [("x-forwarded-for", "100.101.102.103")];

    // The peer is outside the trusted network, and the header does not move it inside
    let tree = Tree::new("[server]\ntrusted_networks = [\"100.64.0.0/10\"]");
    let server = tree.serve();
    assert_eq!(whoami(&server.base(), None, &inside).0, 401);
    assert_eq!(whoami(&server.base(), None, &[]).0, 401);
    assert_eq!(token_field(&server.base(), &inside), "required");
    drop(server);

    // A trusted peer that forwards for someone else is a proxy brain was not told about, whose
    // address says nothing about the client, so the request needs a token
    let tree = Tree::new(TRUST_LOOPBACK);
    let server = tree.serve();
    let base = server.base();
    assert_eq!(whoami(&base, None, &[]).0, 200);
    for header in ["x-forwarded-for", "forwarded"] {
        let sent = [(header, "for=203.0.113.9")];
        assert_eq!(whoami(&base, None, &sent).0, 401, "{header}");
        assert_eq!(token_field(&base, &sent), "required", "{header}");
    }
    assert_eq!(whoami(&base, None, &inside).0, 401);
}

/// The status of a search, of an admin job that takes no body and of an MCP call, with `headers`
fn three_ways_in(base: &str, headers: &[(&str, &str)]) -> [u16; 3] {
    let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
    [
        get(base, None, "/api/search?q=globalword", headers).0,
        post_with(base, None, "/api/admin/relink", &json!(null), headers).0,
        post_with(base, None, "/mcp", &ping, headers).0,
    ]
}

/// The lowercased answer to the CORS preflight a browser sends before a request with the mark
fn preflight(base: &str, path: &str) -> String {
    let addr = base.trim_start_matches("http://");
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .write_all(
            format!(
                "OPTIONS {path} HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nAccess-Control-Request-Method: GET\r\nAccess-Control-Request-Headers: {CLIENT_HEADER}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .unwrap();
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    assert!(!answer.is_empty(), "no answer to OPTIONS {path}");
    answer.to_lowercase()
}

#[test]
fn a_page_in_a_browser_on_a_trusted_machine_is_not_the_owner() {
    let tree = Tree::new(TRUST_LOOPBACK);
    let server = tree.serve();
    let base = server.base();
    let port = base.rsplit(':').next().unwrap().to_string();
    assert_eq!(whoami(&base, None, &[]).0, 200);
    assert_eq!(get(&base, None, "/api/search?q=globalword", &[]).0, 200);

    // A cross-site request, a form post, and a page of a host name pointed at brain's address
    let own_origin = format!("http://127.0.0.1:{port}");
    for headers in [
        [("origin", "https://evil.example")],
        [("origin", "null")],
        [("origin", own_origin.as_str())],
        [("sec-fetch-site", "cross-site")],
        [("sec-fetch-site", "same-origin")],
        [("sec-fetch-site", "same-site")],
        // A typed address, which a redirect can lead anywhere
        [("sec-fetch-site", "none")],
        // An image tag over plain HTTP to an address sends no header that names a page, and no mark
        [NO_MARK],
    ] {
        assert_eq!(three_ways_in(&base, &headers), [401; 3], "{headers:?}");
        assert_eq!(whoami(&base, None, &headers).0, 401, "{headers:?}");
        assert_eq!(token_field(&base, &headers), "required", "{headers:?}");
    }
    assert_eq!(three_ways_in(&base, &[])[0], 200);
    assert_eq!(whoami(&base, None, &[(CLIENT_HEADER, "curl")]).0, 200);

    // A page cannot add the mark: the preflight that would allow it gets no permission
    for path in ["/api/search?q=globalword", "/mcp", "/api/admin/relink"] {
        let answer = preflight(&base, path);
        assert!(!answer.contains("access-control-allow"), "{path}: {answer}");
        assert!(!answer.starts_with("http/1.1 2"), "{path}: {answer}");
    }

    // DNS rebinding: the request reaches brain's address and still names the page's host
    let evil = format!("evil.example:{port}");
    let rebound = [("host", evil.as_str())];
    assert_eq!(three_ways_in(&base, &rebound), [401; 3]);
    assert_eq!(token_field(&base, &rebound), "required");
    for host in [format!("127.0.0.1:{port}"), format!("localhost:{port}")] {
        let named = [("host", host.as_str())];
        assert_eq!(whoami(&base, None, &named).0, 200, "{host}");
        assert_eq!(token_field(&base, &named), "optional", "{host}");
    }
    // A name the server was not told is not its own
    let unknown = format!("brain.example.com:{port}");
    assert_eq!(whoami(&base, None, &[("host", unknown.as_str())]).0, 401);

    // A token still works from a page, as it did
    let token = token::add(&tree.config, "laptop").unwrap();
    let from_page = [("origin", "https://evil.example"), ("host", evil.as_str())];
    assert_eq!(whoami(&base, Some(&token), &from_page).0, 200);
}

#[test]
fn a_listed_host_name_is_this_server_directly_and_through_a_listed_proxy() {
    let tree = Tree::new(&format!(
        "{TRUST_LOOPBACK}\nhosts = [\"brain.example.com\", \"brain\"]"
    ));
    let server = tree.serve();
    let base = server.base();
    let port = base.rsplit(':').next().unwrap().to_string();
    for host in [
        "brain.example.com",
        "Brain.Example.com.",
        "brain",
        "127.0.0.1",
    ] {
        let host = format!("{host}:{port}");
        assert_eq!(
            whoami(&base, None, &[("host", host.as_str())]).0,
            200,
            "{host}"
        );
    }
    let evil = format!("brain.example.com.evil.example:{port}");
    assert_eq!(whoami(&base, None, &[("host", evil.as_str())]).0, 401);
    drop(server);

    let tree = Tree::new(TRUST_TAILNET_BEHIND_PROXY);
    let server = tree.serve();
    let base = server.base();
    let inside = ("x-forwarded-for", "100.101.102.103");
    let through = |host: &'static str| [inside, ("x-forwarded-host", host)];
    assert_eq!(whoami(&base, None, &through("brain.example.com")).0, 200);
    assert_eq!(
        token_field(&base, &through("brain.example.com")),
        "optional"
    );
    for host in ["evil.example", "evil.example, brain.example.com", ""] {
        assert_eq!(whoami(&base, None, &through(host)).0, 401, "{host}");
        assert_eq!(three_ways_in(&base, &through(host)), [401; 3], "{host}");
        assert_eq!(token_field(&base, &through(host)), "required", "{host}");
    }
    // With no forwarded name the proxy's own Host header is the name, and an address is not one
    assert_eq!(whoami(&base, None, &[inside]).0, 401);
    assert_eq!(
        whoami(&base, None, &[inside, ("host", "brain.example.com")]).0,
        200
    );
}

#[test]
fn another_sign_of_an_unlisted_proxy_asks_a_trusted_peer_for_a_token() {
    let tree = Tree::new(TRUST_LOOPBACK);
    let server = tree.serve();
    let base = server.base();
    assert_eq!(whoami(&base, None, &[]).0, 200);
    for sign in [
        ("x-real-ip", "203.0.113.9"),
        ("via", "1.1 edge"),
        ("x-forwarded-host", "brain.example.com"),
        ("x-forwarded-proto", "https"),
        ("cf-connecting-ip", "203.0.113.9"),
        ("true-client-ip", "203.0.113.9"),
    ] {
        assert_eq!(whoami(&base, None, &[sign]).0, 401, "{sign:?}");
        assert_eq!(token_field(&base, &[sign]), "required", "{sign:?}");
    }
}

#[test]
fn with_no_trusted_network_health_says_a_token_is_required() {
    let tree = Tree::new("");
    let server = tree.serve();
    assert_eq!(token_field(&server.base(), &[]), "required");
    assert_eq!(whoami(&server.base(), None, &[]).0, 401);
}

/// Kills the child when the test ends, also on a panic
struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn brain(tree: &Tree, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_brain"));
    cmd.arg("--config")
        .arg(&tree.config_path)
        .args(args)
        .current_dir(&tree.root)
        .env_remove("BRAIN_URL")
        .env_remove("BRAIN_TOKEN")
        .env_remove("XDG_CONFIG_HOME")
        .env("HOME", tree.root.join("home"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    cmd
}

/// The lines `brain serve` prints about its trusted networks before it listens
fn trusted_lines(tree: &Tree) -> Vec<String> {
    let mut child = Kill(
        brain(tree, &["serve", "--listen", "127.0.0.1:0"])
            .spawn()
            .unwrap(),
    );
    let stderr = child.0.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else {
                return;
            };
            if tx.send(line).is_err() {
                return;
            }
        }
    });
    let deadline = Instant::now() + WAIT;
    let mut lines = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = rx
            .recv_timeout(left)
            .expect("serve did not print its start");
        if line.starts_with("listening on ") {
            return lines;
        }

        if line.contains("trusted network") {
            lines.push(line);
        }
    }
}

#[test]
fn serve_names_its_trusted_networks_and_says_when_an_acl_file_turns_them_off() {
    let tree = Tree::new("[server]\ntrusted_networks = [\"100.64.0.0/10\", \"203.0.113.0/24\"]");
    let lines = trusted_lines(&tree);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].contains("100.64.0.0/10, 203.0.113.0/24") && lines[0].contains("needs no token"),
        "{lines:?}"
    );
    assert!(
        lines[1].starts_with("warn: ")
            && lines[1].contains("203.0.113.0/24")
            && lines[1].contains("not a private range"),
        "{lines:?}"
    );

    write(
        &tree.acl(),
        "[client.owner]\ngrants = [{ scope = \"*\", perm = \"admin\" }]\n",
    );
    let lines = trusted_lines(&tree);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("does nothing") && lines[0].contains("every caller needs a token"),
        "{lines:?}"
    );

    assert_eq!(trusted_lines(&Tree::new("")), Vec::<String>::new());
}

#[test]
fn serve_with_no_acl_file_says_so_and_a_missing_named_acl_file_fails() {
    let tree = Tree::new("");
    let mut child = Kill(
        brain(&tree, &["serve", "--listen", "127.0.0.1:0"])
            .spawn()
            .unwrap(),
    );
    let stderr = child.0.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else {
                return;
            };
            if tx.send(line).is_err() {
                return;
            }
        }
    });
    let deadline = Instant::now() + WAIT;
    let (mut note, mut base) = (None, None);
    while note.is_none() || base.is_none() {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = rx
            .recv_timeout(left)
            .expect("serve did not print its start");
        if line.starts_with("acl: ") {
            note = Some(line);
        } else if let Some(url) = line.strip_prefix("listening on ") {
            base = Some(url.to_string());
        }
    }

    let note = note.unwrap();
    assert!(note.contains("every valid token has full access"), "{note}");
    assert!(note.contains(&tree.acl().display().to_string()), "{note}");
    assert!(simple_mode(&base.unwrap()));
    drop(child);

    let named = tree.root.join("grants.toml");
    let named_serve = brain(
        &tree,
        &[
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--acl",
            named.to_str().unwrap(),
        ],
    )
    .spawn()
    .unwrap();
    let mut child = Kill(named_serve);
    let deadline = Instant::now() + WAIT;
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }

        assert!(
            Instant::now() < deadline,
            "serve with a missing --acl kept running"
        );
        thread::sleep(Duration::from_millis(20));
    };
    let mut text = String::new();
    child
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    assert!(!status.success(), "{text}");
    assert!(text.contains("does not exist"), "{text}");
}
