use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use std::{fs, net, thread};

use super::{Tree, paths_of, post, request, write, written};
use crate::ml::rerank::Reranker;
use crate::read::search::SearchResponse;
use crate::serve::http::remote::{http_agent, live_local_server};
use crate::serve::http::{
    admin_api, cli_api, finish, initial_ingest, public_api, server_runtime, spawn, spawn_with,
};
use crate::store::db::Writer;
use crate::store::sqlite::Db;
use crate::testing::{BLOCKED, NO_WAIT};
use crate::{serve::token, store::sqlite};

#[test]
fn an_idle_blocking_thread_keeps_its_warm_readers_past_tokio_s_ten_seconds() {
    let rt = server_runtime().unwrap();
    let thread_of = || {
        rt.block_on(rt.spawn_blocking(|| thread::current().id()))
            .unwrap()
    };
    let first = thread_of();
    // Tokio ends an idle blocking thread after 10 s unless the runtime says otherwise
    thread::sleep(Duration::from_secs(11));
    assert_eq!(thread_of(), first);
}

#[test]
fn health_and_search_answer_while_the_first_ingest_runs() {
    let tree = Tree::new();
    let agent = token::add(&tree.config, "agent").unwrap();
    // Index the tree, then add a note the first ingest has still to pick up
    let writer = Writer::open(&tree.config).unwrap();
    write(
        &tree.config.vault.join("global/late.md"),
        "---\ntitle: Late\n---\n\nlateword body\n",
    );
    let indexing = Arc::new(AtomicBool::new(true));
    let server = spawn_with(
        tree.config.clone(),
        writer.clone(),
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
        Arc::clone(&indexing),
        None,
    )
    .unwrap();
    let base = server.base();
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    #[expect(
        clippy::redundant_clone,
        reason = "the test holds its writer handle to the end, a Writer drop shuts the writer down"
    )]
    let ingest = initial_ingest(tree.config.clone(), writer.clone(), indexing, move || {
        let _ = gate_rx.recv_timeout(Duration::from_secs(30));
    });

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        // The gate holds the flag up after the ingest ends, so this sees the late note
        let (status, body) = request(&base, Some(&agent), "/api/search?q=lateword");
        assert_eq!(status, 200, "{body}");
        if paths_of(&body).contains(&"vault/global/late.md".to_string()) {
            break;
        }
        assert!(Instant::now() < deadline, "late note never indexed");
        thread::sleep(Duration::from_millis(20));
    }
    let (status, body) = request(&base, Some(&agent), "/api/search?q=publicword");
    assert_eq!(status, 200, "{body}");
    assert!(!paths_of(&body).is_empty(), "{body}");

    let (status, body) = request(&base, None, "/health");
    assert_eq!(status, 200, "{body}");
    let health: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(health["indexing"], true, "{body}");
    assert!(health["docs"].as_i64().unwrap() > 0, "{body}");

    gate_tx.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (_, body) = request(&base, None, "/health");
        let health: serde_json::Value = serde_json::from_str(&body).unwrap();
        if health["indexing"] == false {
            break;
        }
        assert!(Instant::now() < deadline, "indexing never ended");
        thread::sleep(Duration::from_millis(20));
    }
    ingest.join().unwrap();
}

#[test]
fn shutdown_returns_while_the_first_ingest_runs() {
    let tree = Tree::new();
    let writer = Writer::open(&tree.config).unwrap();
    let indexing = Arc::new(AtomicBool::new(true));
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    let ingest = initial_ingest(tree.config, writer.clone(), indexing, move || {
        let _ = gate_rx.recv_timeout(Duration::from_secs(30));
    });
    let (done_tx, done_rx) = mpsc::channel();
    thread::spawn(move || {
        finish([ingest, thread::spawn(|| {})], writer);
        let _ = done_tx.send(());
    });
    let returned = done_rx.recv_timeout(Duration::from_secs(10));
    let _ = gate_tx.send(());
    assert!(returned.is_ok(), "shutdown blocked on the first ingest");
}

/// A reranker whose model counts as loaded until the rerank thread drops it
struct Loaded(Arc<AtomicBool>);

impl Reranker for Loaded {
    fn score(&mut self, _query: &str, docs: &[String]) -> anyhow::Result<Vec<f32>> {
        Ok(vec![0.5; docs.len()])
    }

    fn warm(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl Drop for Loaded {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[test]
fn shutdown_drops_the_rerank_model_while_a_writer_clone_lives() {
    let tree = Tree::new();
    let loaded = Arc::new(AtomicBool::new(false));
    let writer = Writer::spawn_configured(
        &tree.config,
        None,
        Some(Box::new(Loaded(Arc::clone(&loaded)))),
        None,
    )
    .unwrap();
    assert!(writer.warm_rerank(NO_WAIT));
    assert!(loaded.load(Ordering::SeqCst));
    // A job that never ends keeps its clone, the way a stuck nightly job does
    let clone = writer.clone();
    let (done_tx, done_rx) = mpsc::channel();
    let started = Instant::now();
    thread::spawn(move || {
        finish([thread::spawn(|| {}), thread::spawn(|| {})], writer);
        let _ = done_tx.send(());
    });
    let returned = done_rx.recv_timeout(BLOCKED);
    assert!(returned.is_ok(), "shutdown never returned");
    assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
    assert!(
        !loaded.load(Ordering::SeqCst),
        "the rerank thread still held its model"
    );
    assert!(clone.log_event(Db::Index, "after", "{}").is_err());
}

#[test]
fn every_4xx_under_api_carries_the_json_error_body_the_spool_reads() {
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

    // A body failing `Json<Remember>`, an unknown route and a wrong method all come from axum
    let (bad_status, bad_body) = post(
        &base,
        Some(&agent),
        "/api/remember",
        &serde_json::json!({ "nope": 1 }),
    );
    let (route_status, route_body) =
        post(&base, Some(&agent), "/api/nothing", &serde_json::json!({}));
    let (method_status, method_body) = request(&base, Some(&agent), "/api/remember");
    for (status, body) in [
        (bad_status, bad_body),
        (route_status, route_body),
        (method_status, method_body),
    ] {
        assert!((400..500).contains(&status), "{status} {body}");
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(value.get("error").is_some(), "{status} {body}");
    }

    // rmcp refuses a body that is not JSON-RPC and an unknown protocol version in plain text
    let client = http_agent();
    for (version, payload) in [("2025-06-18", "not json"), ("1999-01-01", "{}")] {
        let mut response = client
            .post(format!("{base}/mcp"))
            .header("authorization", format!("Bearer {agent}"))
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", version)
            .send(payload.as_bytes())
            .unwrap();
        let status = response.status().as_u16();
        let body = response.body_mut().read_to_string().unwrap();
        assert!((400..500).contains(&status), "{status} {body}");
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(value.get("error").is_some(), "{status} {body}");
    }
}

/// The stable HTTP API. A change here breaks every client of `/api/v1`, so edit it on purpose
const PUBLIC_V1: &[(&str, &[&str])] = &[
    ("/api/v1/search", &["GET"]),
    ("/api/v1/whoami", &["GET"]),
    ("/api/v1/docs/{id}", &["GET"]),
    ("/api/v1/context", &["GET"]),
    ("/api/v1/remember", &["POST"]),
    ("/api/v1/edit", &["POST"]),
    ("/api/v1/forget", &["POST"]),
    ("/api/v1/handoff", &["GET", "POST"]),
    ("/api/v1/inbox", &["POST"]),
    ("/api/v1/capture", &["POST"]),
];

const METHODS: [&str; 5] = ["GET", "POST", "PUT", "DELETE", "PATCH"];

/// The status a request with no token and no body gets
fn status_of(base: &str, method: &str, path: &str) -> u16 {
    let agent = http_agent();
    let url = format!("{base}{path}");
    let response = match method {
        "GET" => agent.get(&url).call(),
        "POST" => agent.post(&url).send_empty(),
        "PUT" => agent.put(&url).send_empty(),
        "DELETE" => agent.delete(&url).call(),
        _ => agent.patch(&url).send_empty(),
    };
    response.unwrap().status().as_u16()
}

#[test]
fn the_public_api_is_pinned_and_every_route_answers_under_api_and_api_v1() {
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
    // A request with no token gets 405 for a method a path lacks, and 401 or 4xx for one it has
    let methods_at = |path: &str| -> Vec<String> {
        METHODS
            .iter()
            .filter(|method| !matches!(status_of(&base, method, path), 404 | 405))
            .map(|method| (*method).to_string())
            .collect()
    };

    let mut public = Vec::new();
    let lists = [
        ("public", public_api()),
        ("cli", cli_api()),
        ("admin", admin_api()),
    ];
    for (list, routes) in lists {
        for (path, _) in routes {
            let sent = path.replace("{id}", "index:1");
            let v1 = methods_at(&format!("/api/v1{sent}"));
            // A path the router lacks answers 401 to every method, so a real route refuses one
            let routed = !v1.is_empty() && v1.len() < METHODS.len();
            assert!(routed, "{path} is not served under /api/v1: {v1:?}");
            assert_eq!(v1, methods_at(&format!("/api{sent}")), "{path}");
            if list == "public" {
                public.push((format!("/api/v1{path}"), v1));
            }
        }
    }
    let pinned: Vec<(String, Vec<String>)> = PUBLIC_V1
        .iter()
        .map(|(path, methods)| {
            let methods = methods.iter().map(|method| (*method).to_string());
            ((*path).to_string(), methods.collect())
        })
        .collect();
    assert_eq!(public, pinned, "the public API changed, see PUBLIC_V1");
    // With no token a path the router lacks answers 401, so these send one
    for path in ["/api/v1/nothing", "/api/v1/ui/api/complete"] {
        let (status, body) = request(&base, Some(&agent), path);
        assert_eq!(status, 404, "{path}: {body}");
    }
}

#[test]
fn api_v1_answers_as_the_unversioned_route_does() {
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
    let twins = |path: &str| {
        let old = request(&base, Some(&agent), &format!("/api{path}"));
        let new = request(&base, Some(&agent), &format!("/api/v1{path}"));
        assert_eq!(old.0, new.0, "{path}: {} {}", old.1, new.1);
        (old, new)
    };

    let ((status, old), (_, new)) = twins("/search?q=publicword");
    assert_eq!(status, 200, "{old}");
    assert_eq!(paths_of(&old), paths_of(&new));
    let result: SearchResponse = serde_json::from_str(&old).unwrap();
    let id = result.hits[0].id.clone();
    for path in [
        "/whoami".to_string(),
        format!("/docs/{id}"),
        "/context?project=shop".to_string(),
        "/docs/personal:1".to_string(),
    ] {
        let ((_, old), (_, new)) = twins(&path);
        assert_eq!(old, new, "{path}");
    }
    let (status, _) = request(&base, None, "/api/v1/whoami");
    assert_eq!(status, 401);

    let (status, body) = post(
        &base,
        Some(&agent),
        "/api/v1/remember",
        &serde_json::json!({
            "name": "versioned", "body": "versionedword\n", "scope": "project", "project": "shop",
            "agent": "agent", "session": "s", "idempotency_key": "versioned-1"
        }),
    );
    assert_eq!(status, 200, "{body}");
    let (status, again) = post(
        &base,
        Some(&agent),
        "/api/remember",
        &serde_json::json!({
            "name": "versioned", "body": "versionedword\n", "scope": "project", "project": "shop",
            "agent": "agent", "session": "s", "idempotency_key": "versioned-1"
        }),
    );
    assert_eq!((status, written(&again).id), (200, written(&body).id));
}

/// A search for the check queued behind a slow embed and read as no server, and logged a query
#[test]
fn the_local_server_check_runs_no_search() {
    let tree = Tree::new();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer.clone(),
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let queries = || -> i64 {
        writer.flush_git().unwrap();
        sqlite::open_reader(&tree.config.index_db())
            .unwrap()
            .query_row("SELECT count(*) FROM queries", [], |row| row.get(0))
            .unwrap()
    };
    let before = queries();

    let local = live_local_server(&tree.config).expect("the server takes its own token");
    assert_eq!(local.url, server.base());
    assert_eq!(queries(), before, "the check logged a search");

    let path = tree.config.data_dir.join("server.json");
    let real = fs::read(&path).unwrap();
    fs::write(
        &path,
        serde_json::json!({ "url": local.url, "token": "not-this-server" }).to_string(),
    )
    .unwrap();
    assert!(live_local_server(&tree.config).is_none());
    fs::write(&path, real).unwrap();
}

/// An older server with no `/api/whoami`, or another service on the port, answers 404
#[test]
fn a_404_from_whoami_is_not_the_local_server() {
    let tree = Tree::new();
    let listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    // Gives up at NO_WAIT, so a client that never connects ends the test instead of hanging it
    let answer = thread::spawn(move || {
        let until = Instant::now() + NO_WAIT;
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(_) if Instant::now() < until => thread::sleep(Duration::from_millis(10)),
                Err(_) => return false,
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(NO_WAIT)).unwrap();
        let _ = stream.read(&mut [0u8; 2048]);
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        true
    });
    fs::write(
        tree.config.data_dir.join("server.json"),
        serde_json::json!({ "url": url, "token": "t" }).to_string(),
    )
    .unwrap();
    assert!(live_local_server(&tree.config).is_none());
    assert!(answer.join().unwrap(), "the client never asked the server");
}
