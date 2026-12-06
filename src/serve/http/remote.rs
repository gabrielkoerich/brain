use std::fs;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use ureq::typestate::WithoutBody;

use crate::config::Config;
use crate::read::context::{SessionActivity, SessionContext};
use crate::read::search::{Note, Part, SearchResponse};
use crate::store::db::Written;
use crate::store::filters::Filters;
use crate::vault::session;
use crate::vault::session::Unreachable;

/// Where a running server tells the CLI on its host how to reach it
#[derive(Debug, Serialize, Deserialize)]
pub struct LocalServer {
    pub url: String,
    pub token: String,
}

pub(super) fn local_server_path(config: &Config) -> PathBuf {
    config.data_dir.join("server.json")
}

/// A wildcard listen address is reached on the loopback of its family
pub(super) fn local_url(addr: SocketAddr) -> String {
    let ip = match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    format!("http://{}", SocketAddr::new(ip, addr.port()))
}

/// The token is the owner's, so only the user who runs the server reads the file
pub(super) fn write_local_server(path: &Path, local: &LocalServer) -> Result<()> {
    let parent = path.parent().context("server.json has no parent")?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let tmp = path.with_extension("json.tmp");
    let _ = fs::remove_file(&tmp);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(&tmp)
        .with_context(|| format!("create {}", tmp.display()))?;
    Write::write_all(&mut file, &serde_json::to_vec(local)?)
        .with_context(|| format!("write {}", tmp.display()))?;
    file.sync_all()
        .with_context(|| format!("sync {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))
}

/// The server that runs beside this CLI, read from its `server.json`
pub fn local_server(config: &Config) -> Option<LocalServer> {
    let bytes = fs::read(local_server_path(config)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/**
 * The server named in `server.json` while it still takes the token written there. The token is new
 * at each start, so a file a killed server left behind, or another server on that port, never matches
 **/
pub fn live_local_server(config: &Config) -> Option<LocalServer> {
    let local = local_server(config)?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(5)))
        .build()
        .into();
    let url = format!("{}/api/whoami", local.url.trim_end_matches('/'));
    let status = agent
        .get(&url)
        .header("authorization", &format!("Bearer {}", local.token))
        .call()
        .ok()?
        .status()
        .as_u16();
    (status == 200).then_some(local)
}

pub fn remote_search(
    base: &str,
    token: &str,
    query: &str,
    filters: &Filters,
) -> Result<SearchResponse> {
    remote_search_within(base, token, query, filters, HTTP_TIMEOUT)
}

/// A search that gives up after `timeout`, for a caller that runs many against another host
pub fn remote_search_within(
    base: &str,
    token: &str,
    query: &str,
    filters: &Filters,
    timeout: Duration,
) -> Result<SearchResponse> {
    let url = format!("{}/api/search", base.trim_end_matches('/'));
    let agent = agent_within(timeout);
    let mut req = session::with_token(agent.get(&url), token).query("q", query);
    if let Some(scope) = &filters.scope {
        req = req.query("scope", scope);
    }
    if let Some(project) = &filters.project {
        req = req.query("project", project);
    }
    if let Some(source) = &filters.source {
        req = req.query("source", source);
    }
    if let Some(doc_type) = &filters.doc_type {
        req = req.query("type", doc_type);
    }
    if let Some(status) = &filters.status {
        req = req.query("status", status);
    }
    if let Some(project) = &filters.boost_project {
        req = req.query("boost_project", project);
    }
    req = req.query("limit", filters.limit.to_string());
    if !filters.rerank {
        req = req.query("rerank", "false");
    }
    if filters.debug.rows.is_some() {
        req = req.query("trace", "true");
    }
    let (status, body) = send(req)?;
    if status != 200 {
        return Err(status_error(status, &body, token));
    }
    Ok(serde_json::from_str(&body)?)
}

pub fn remote_context(
    base: &str,
    token: &str,
    project: &str,
    current: Option<&str>,
) -> Result<SessionContext> {
    let url = format!("{}/api/context", base.trim_end_matches('/'));
    let agent = http_agent();
    let mut req = session::with_token(agent.get(&url), token).query("project", project);
    if let Some(current) = current {
        req = req.query("session", current);
    }
    let (status, body) = send(req)?;
    if status != 200 {
        return Err(status_error(status, &body, token));
    }
    Ok(serde_json::from_str(&body)?)
}

pub fn remote_session_activity(
    base: &str,
    token: &str,
    project: &str,
    session: &str,
) -> Result<SessionActivity> {
    let url = format!("{}/api/session-activity", base.trim_end_matches('/'));
    let agent = http_agent();
    let req = session::with_token(agent.get(&url), token)
        .query("project", project)
        .query("session", session);
    let (status, body) = send(req)?;
    if status != 200 {
        return Err(status_error(status, &body, token));
    }
    Ok(serde_json::from_str(&body)?)
}

pub fn remote_get(base: &str, token: &str, id: &str, part: Part<'_>) -> Result<Note> {
    remote_get_within(base, token, id, part, HTTP_TIMEOUT)
}

/// A get that gives up after `timeout`
pub fn remote_get_within(
    base: &str,
    token: &str,
    id: &str,
    part: Part<'_>,
    timeout: Duration,
) -> Result<Note> {
    let url = format!("{}/api/docs/{id}", base.trim_end_matches('/'));
    let agent = agent_within(timeout);
    let mut req = session::with_token(agent.get(&url), token);
    for (key, value) in [
        ("section", part.section),
        ("lines", part.lines),
        ("turns", part.turns),
    ] {
        if let Some(value) = value {
            req = req.query(key, value);
        }
    }
    let (status, body) = send(req)?;
    if status != 200 {
        return Err(status_error(status, &body, token));
    }
    Ok(serde_json::from_str(&body)?)
}

/// The project's handoff note, None when it has none
pub fn remote_handoff(base: &str, token: &str, project: &str) -> Result<Option<Note>> {
    let url = format!("{}/api/handoff", base.trim_end_matches('/'));
    let agent = http_agent();
    let req = session::with_token(agent.get(&url), token).query("project", project);
    let (status, body) = send(req)?;
    if status != 200 {
        return Err(status_error(status, &body, token));
    }
    Ok(serde_json::from_str(&body)?)
}

pub fn remote_write(base: &str, token: &str, path: &str, body: &impl Serialize) -> Result<Written> {
    remote_post(base, token, path, body)
}

/// Posts JSON to the server and reads its JSON answer
pub fn remote_post<T: DeserializeOwned>(
    base: &str,
    token: &str,
    path: &str,
    body: &impl Serialize,
) -> Result<T> {
    let (status, text) = post_json(&http_agent(), base, token, path, body)?;
    if status != 200 {
        return Err(status_error(status, &text, token));
    }
    Ok(serde_json::from_str(&text)?)
}

/// A maintenance job runs for minutes on a large vault, and its error is the owner's to read
const ADMIN_TIMEOUT: Duration = Duration::from_hours(1);

/// Runs a maintenance job on the server, which holds the writer
pub fn remote_admin<T: DeserializeOwned>(
    base: &str,
    token: &str,
    job: &str,
    body: &impl Serialize,
) -> Result<T> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(ADMIN_TIMEOUT))
        .build()
        .into();
    let (status, text) = post_json(&agent, base, token, &format!("api/admin/{job}"), body)?;
    if status != 200 {
        bail!("brain server returned {status} for {job}: {text}");
    }
    Ok(serde_json::from_str(&text)?)
}

fn post_json(
    agent: &ureq::Agent,
    base: &str,
    token: &str,
    path: &str,
    body: &impl Serialize,
) -> Result<(u16, String)> {
    let url = format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    );
    let payload = serde_json::to_vec(body)?;
    let mut response = session::with_token(agent.post(&url), token)
        .header("content-type", "application/json")
        .send(payload)
        .map_err(|err| Unreachable(format!("{url}: {err}")))?;
    let status = response.status().as_u16();
    let text = response
        .body_mut()
        .read_to_string()
        .map_err(|err| Unreachable(format!("read {url}: {err}")))?;
    Ok((status, text))
}

/// How long a read from the CLI waits for the server
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

/// What a read says when this machine's login has no token and the server asks for one
const NO_TOKEN: &str = "brain server returned 401: this machine has no token, and the server asks for one from this address. Set BRAIN_TOKEN, or pipe a token to `brain login --url <URL>`";

/// A 5xx, a timeout, or an error without brain's JSON body means brain is not serving, any other
/// status is the caller's error
fn status_error(status: u16, body: &str, token: &str) -> anyhow::Error {
    let from_brain = serde_json::from_str::<serde_json::Value>(body)
        .is_ok_and(|value| value.get("error").is_some());
    if status == 401 && from_brain && token.is_empty() {
        return anyhow::anyhow!(NO_TOKEN);
    }

    if status >= 500 || status == 408 || (status >= 400 && !from_brain) {
        return Unreachable(format!("brain server returned {status}")).into();
    }

    anyhow::anyhow!("brain server returned {status}: {body}")
}

pub(super) fn http_agent() -> ureq::Agent {
    agent_within(HTTP_TIMEOUT)
}

fn agent_within(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .build()
        .into()
}

pub(super) fn send(req: ureq::RequestBuilder<WithoutBody>) -> Result<(u16, String)> {
    let mut response = req.call().map_err(|err| Unreachable(err.to_string()))?;
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .read_to_string()
        .map_err(|err| Unreachable(format!("read the response: {err}")))?;
    Ok((status, body))
}
