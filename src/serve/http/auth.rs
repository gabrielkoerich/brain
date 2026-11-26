use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::Form;
use axum::extract::{ConnectInfo, MatchedPath, Query, Request, State};
use axum::http::header::{ACCEPT, AUTHORIZATION, HOST, ORIGIN, SET_COOKIE};
use axum::http::uri::{Authority, PathAndQuery};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::IntoResponse;
use axum::response::{Html, Redirect, Response};
use serde::Deserialize;
use tokio::task::spawn_blocking;

#[cfg(test)]
use super::tests;
use super::{ApiError, AppState};
use crate::config::{Config, Net};
use crate::serve::login::Transport;
use crate::serve::mcp::Caller;
use crate::serve::{login, render, token, ui};
use crate::store::acl::{Access, Acl, refused_line};
use crate::vault::session::CLIENT_HEADER;

/// The header an auth proxy sets to the client name the UI serves
const REMOTE_USER: &str = "remote-user";

/// When the server last warned that it dropped a `Remote-User` header
static REMOTE_USER_WARNED: Mutex<Option<Instant>> = Mutex::new(None);

const REMOTE_USER_WARN_EVERY: Duration = Duration::from_hours(1);

/// A listed proxy may name the host and the scheme the browser used
pub(super) const FORWARDED_HOST: &str = "x-forwarded-host";

const FORWARDED_PROTO: &str = "x-forwarded-proto";

/// A listed proxy appends the address it took the request from
pub(super) const FORWARDED_FOR: &str = "x-forwarded-for";

/// The RFC 7239 header, which like `FORWARDED_FOR` marks a request that came through a proxy
pub(super) const FORWARDED: &str = "forwarded";

/// The headers a proxy or a CDN adds. A request that carries one from a peer that is not a listed
/// proxy came through a proxy brain was not told about
pub(super) const PROXY_SIGNS: [&str; 8] = [
    FORWARDED_FOR,
    FORWARDED,
    FORWARDED_HOST,
    FORWARDED_PROTO,
    "x-real-ip",
    "via",
    "cf-connecting-ip",
    "true-client-ip",
];

const SEC_FETCH_SITE: &str = "sec-fetch-site";

/// When the server last warned that a proxy it does not know forwarded a request
static UNLISTED_PROXY_WARNED: Mutex<Option<Instant>> = Mutex::new(None);

pub(super) const LOGIN_PATH: &str = "/ui/login";

pub(super) const LOGOUT_PATH: &str = "/ui/logout";

/// Only a proxy in `[ui] remote_user_proxies` may set `Remote-User`. With none listed it is dropped
pub(super) async fn remote_user_gate(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    if !req.headers().contains_key(REMOTE_USER) {
        return next.run(req).await;
    }

    if state.config.ui.remote_user_proxies.is_empty() {
        warn_remote_user_dropped();
        req.headers_mut().remove(REMOTE_USER);
        return next.run(req).await;
    }

    if from_proxy(&state, peer(&req)) {
        return next.run(req).await;
    }

    ApiError::unauthorized().into_response()
}

/**
 * A request under `/api` or on `/mcp` with no `Authorization` header, from a caller on a trusted
 * network, gets the header here with this process's own secret and the caller's address. Every
 * route then resolves it in `token_caller`, as it resolves a token, so no route has a second way
 * in. A request that carries the header is never touched, so a bad token stays a 401. `/ui` keeps
 * its own login
 **/
pub(super) async fn trusted_gate(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path();
    let api = path.starts_with("/api/") || path == "/mcp" || path.starts_with("/mcp/");
    if api
        && !req.headers().contains_key(AUTHORIZATION)
        && let Some(ip) = trusted_client(&state, &req)
        && let Ok(value) = HeaderValue::from_str(&format!("Bearer {}@{ip}", state.net_token))
    {
        req.headers_mut().insert(AUTHORIZATION, value);
    }

    next.run(req).await
}

/**
 * The caller's address when it needs no token. The server runs with no acl file, the address is
 * inside `[server] trusted_networks`, and the request is not a browser's: until this rule a page
 * could not send a request brain took, since it has no token, so a request a page can send is
 * refused here. See `from_a_page` and `names_this_server`
 **/
pub(super) fn trusted_client(state: &AppState, req: &Request) -> Option<IpAddr> {
    let trusted = &state.config.server.trusted_networks;
    if trusted.is_empty()
        || !state
            .acl
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_open()
    {
        return None;
    }

    let headers = req.headers();
    let peer = peer(req)?;
    let proxies = &state.config.ui.remote_user_proxies;
    let host = headers
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .or_else(|| req.uri().authority().map(Authority::as_str));
    if from_a_page(headers)
        || !names_this_server(&state.config.server.hosts, proxies, peer, headers, host)
    {
        return None;
    }

    let inside = |ip: IpAddr| trusted.iter().any(|net| net.contains(ip));
    match client_addr(proxies, peer, headers) {
        Client::At(ip) => inside(ip).then_some(ip),
        Client::Unknown => None,
        Client::UnlistedProxy => {
            if inside(peer) {
                warn_unlisted_proxy(peer);
            }

            None
        }
    }
}

/**
 * A program sends `CLIENT_HEADER`, as brain's CLI, hooks and MCP bridge do with no token. A page
 * cannot add it to a cross-site request without a preflight, which brain never answers, so an
 * image tag or a form on a page that knows brain's address sends a request without it. A browser
 * also sends `Origin` with a cross-site request and with every POST, and `Sec-Fetch-Site` with
 * every request over HTTPS, and no brain client sends either, so one of them means a page too
 **/
pub(super) fn from_a_page(headers: &HeaderMap) -> bool {
    !headers.contains_key(CLIENT_HEADER)
        || headers.contains_key(ORIGIN)
        || headers.contains_key(SEC_FETCH_SITE)
}

/// The host of a `Host` or `X-Forwarded-Host` value: no port, no brackets, no last dot, lowercase
pub(super) fn host_name(value: &str) -> Option<String> {
    let value = value.trim();
    let digits = |port: &str| port.bytes().all(|byte| byte.is_ascii_digit());
    let host = match value.strip_prefix('[') {
        Some(rest) => {
            let (host, after) = rest.split_once(']')?;
            // Only a port may follow the bracket, so `[::1].evil.example` is no address
            if !after.is_empty() && !after.strip_prefix(':').is_some_and(digits) {
                return None;
            }

            host
        }
        None => match value.rsplit_once(':') {
            Some((host, port)) if digits(port) => host,
            _ => value,
        },
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/**
 * Whether the request names this server, the guard against DNS rebinding: a page whose host name
 * was pointed at brain's address is the same origin to its browser and comes from a trusted peer,
 * and its requests still carry the page's name. On a direct connection `host` must be an address,
 * `localhost` or one of `hosts`. Through a listed proxy the name is what the proxy forwarded, each
 * entry of `X-Forwarded-Host` or else `host`, and must be one of `hosts`, which the config load
 * requires beside a listed proxy, since a proxy with a catch-all route forwards any name
 **/
pub(super) fn names_this_server(
    hosts: &[String],
    proxies: &[Net],
    peer: IpAddr,
    headers: &HeaderMap,
    host: Option<&str>,
) -> bool {
    let known = |name: &str| hosts.iter().any(|have| have.eq_ignore_ascii_case(name));
    if !proxies.iter().any(|net| net.contains(peer)) {
        return host.and_then(host_name).is_some_and(|name| {
            name == "localhost" || name.parse::<IpAddr>().is_ok() || known(&name)
        });
    }

    let mut forwarded = Vec::new();
    for value in headers.get_all(FORWARDED_HOST) {
        let Ok(value) = value.to_str() else {
            return false;
        };
        forwarded.extend(value.split(','));
    }
    if forwarded.is_empty() {
        forwarded.extend(host);
    }
    !forwarded.is_empty()
        && forwarded
            .into_iter()
            .all(|entry| host_name(entry).is_some_and(|name| known(&name)))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Client {
    At(IpAddr),
    /// A listed proxy sent no address brain can read
    Unknown,
    /// The peer is not a listed proxy and the request says it was forwarded
    UnlistedProxy,
}

/**
 * The address a request came from. It is the TCP peer, unless the peer is one of `proxies`. Then
 * it is the last entry of `X-Forwarded-For` that is not itself one of `proxies`, read from the
 * right: each proxy appends the peer it took the request from, so the entries a listed proxy
 * added are at the end, and everything to their left is what the client sent and is never read.
 * An entry that does not parse ends the walk with no address. A forwarding header from a peer
 * that is not listed is never read, and it also means a proxy brain was not told about stands in
 * front, whose own address says nothing about the client, so that request has no address either
 **/
pub(super) fn client_addr(proxies: &[Net], peer: IpAddr, headers: &HeaderMap) -> Client {
    let listed = |ip: IpAddr| proxies.iter().any(|net| net.contains(ip));
    if !listed(peer) {
        if PROXY_SIGNS.iter().any(|name| headers.contains_key(*name)) {
            return Client::UnlistedProxy;
        }

        return Client::At(peer.to_canonical());
    }

    // Several header lines are one list, in the order they were sent
    let mut entries = Vec::new();
    for value in headers.get_all(FORWARDED_FOR) {
        let Ok(value) = value.to_str() else {
            return Client::Unknown;
        };
        entries.extend(value.split(','));
    }
    for entry in entries.into_iter().rev() {
        let Ok(ip) = entry.trim().parse::<IpAddr>() else {
            return Client::Unknown;
        };
        if !listed(ip) {
            return Client::At(ip.to_canonical());
        }
    }
    Client::Unknown
}

fn warn_unlisted_proxy(peer: IpAddr) {
    let mut last = UNLISTED_PROXY_WARNED
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if last.is_some_and(|at| at.elapsed() < REMOTE_USER_WARN_EVERY) {
        return;
    }

    *last = Some(Instant::now());
    eprintln!(
        "warn: a request from {peer} carries a forwarding header, and {peer} is not in [ui] remote_user_proxies, so it needs a token. To take the client address from that proxy, list it there"
    );
}

/// What the server says at start about `[server] trusted_networks`, one line each
pub(super) fn trusted_notice(config: &Config, acl: &Acl) -> Vec<String> {
    let trusted = &config.server.trusted_networks;
    let proxies = &config.ui.remote_user_proxies;
    if trusted.is_empty() {
        return Vec::new();
    }

    let list = trusted
        .iter()
        .map(Net::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if !acl.is_open() {
        return vec![format!(
            "trusted networks: [server] trusted_networks ({list}) does nothing while an acl file gives each client its grants, so every caller needs a token"
        )];
    }

    let mut lines = vec![format!(
        "trusted networks: a caller from {list} needs no token and has the owner's access"
    )];
    for net in trusted.iter().filter(|net| !net.is_private()) {
        lines.push(format!(
            "warn: trusted network {net} is not a private range, so callers from the internet need no token"
        ));
    }
    for net in trusted.iter().filter(|net| net.holds_loopback()) {
        lines.push(format!(
            "warn: trusted network {net} holds loopback, so every program on this host needs no token, and so does every caller of anything here that forwards to brain without a forwarding header, such as a published container port or an SSH tunnel"
        ));
    }
    for proxy in proxies {
        if let Some(net) = trusted.iter().find(|net| net.overlaps(proxy)) {
            lines.push(format!(
                "warn: the proxy {proxy} is inside the trusted network {net}. brain takes the client from its X-Forwarded-For, so check that the proxy sets it for every request"
            ));
        }
    }
    lines
}

/// The path prefixes whose 403 answers are logged
const REFUSAL_PREFIXES: [&str; 3] = ["/api", "/mcp", "/ui"];

pub(super) fn refusal_prefix(path: &str) -> Option<&'static str> {
    REFUSAL_PREFIXES.into_iter().find(|prefix| {
        path.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// The client behind the credentials of a refused request, looked up only once it was refused
fn refused_client(state: &AppState, creds: UiCreds) -> Option<String> {
    match creds {
        UiCreds::RemoteUser(user) => Some(user),
        UiCreds::Token(token) => token_caller(state, &token).ok().map(|caller| caller.client),
    }
}

/**
 * Logs each 403 under `/api`, `/mcp` and `/ui` with the client, the method and the route. The
 * route is the pattern, so a note path in the URL stays out of the log. A request whose
 * credentials name no client logs nothing, so a caller with no token cannot fill the log
 **/
pub(super) async fn log_refused(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let Some(prefix) = refusal_prefix(req.uri().path()) else {
        return next.run(req).await;
    };

    let headers = req.headers();
    let creds = if prefix == "/ui" {
        ui_creds(headers).ok()
    } else {
        bearer(headers).map(|token| UiCreds::Token(token.to_string()))
    };
    let method = req.method().clone();
    let matched = req.extensions().get::<MatchedPath>().cloned();
    let response = next.run(req).await;
    if response.status() != StatusCode::FORBIDDEN {
        return response;
    }

    let Some(creds) = creds else {
        return response;
    };

    let client = spawn_blocking(move || refused_client(&state, creds)).await;
    let Ok(Some(client)) = client else {
        return response;
    };

    // A nested service matches under a private wildcard name, which says less than its prefix
    let route = matched
        .as_ref()
        .map(MatchedPath::as_str)
        .filter(|route| !route.contains("__private"))
        .unwrap_or(prefix);
    let line = refused_line(&client, &format!("{method} {route}"));
    #[cfg(test)]
    tests::note_refused(&line);
    eprintln!("{line}");
    response
}

fn peer(req: &Request) -> Option<IpAddr> {
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip())
}

/// The TCP peer decides, since a caller can write any X-Forwarded-For
pub(super) fn from_proxy(state: &AppState, peer: Option<IpAddr>) -> bool {
    let proxies = &state.config.ui.remote_user_proxies;
    peer.is_some_and(|ip| proxies.iter().any(|net| net.contains(ip)))
}

/// The host the browser sent the request to, as a listed proxy names it or as `Host` says
fn request_host<'a>(state: &AppState, peer: Option<IpAddr>, req: &'a Request) -> Option<&'a str> {
    let headers = req.headers();
    if from_proxy(state, peer)
        && let Some(host) = headers
            .get(FORWARDED_HOST)
            .and_then(|value| value.to_str().ok())
    {
        return host.split(',').next().map(str::trim);
    }

    headers
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .or_else(|| req.uri().authority().map(Authority::as_str))
}

/**
 * Guards every `/ui` path but the assets. A write that the login cookie authenticates, and a
 * login or a logout without a bearer header, must come from a page on this host, else 403. A
 * browser GET for a page that answers 401 goes to the login page instead, while a script, a
 * bearer caller, a non-GET request and `/ui/api` keep the 401
 **/
pub(super) async fn ui_gate(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if (path != "/ui" && !path.starts_with("/ui/")) || path.starts_with("/ui/assets/") {
        return next.run(req).await;
    }

    let headers = req.headers();
    let bearer_sent = bearer(headers).is_some();
    let cookie_sent = login::token(headers).is_some();
    let open = path == LOGIN_PATH || path == LOGOUT_PATH;
    let safe = matches!(*req.method(), Method::GET | Method::HEAD);
    if !safe
        && !bearer_sent
        && (cookie_sent || open)
        && !login::same_origin(headers, request_host(&state, peer(&req), &req))
    {
        return ApiError::forbidden().into_response();
    }

    if open {
        return next.run(req).await;
    }

    let page = req.method() == Method::GET
        && !bearer_sent
        && !path.starts_with("/ui/api/")
        && headers
            .get(ACCEPT)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("text/html"));
    let target = req
        .uri()
        .path_and_query()
        .map_or(path, PathAndQuery::as_str)
        .to_string();
    let response = next.run(req).await;
    if !page || response.status() != StatusCode::UNAUTHORIZED {
        return response;
    }

    let to = format!("{LOGIN_PATH}?next={}", render::encode(&target));
    if cookie_sent {
        // A revoked or unknown token stays in the cookie until it is cleared
        return ([(SET_COOKIE, login::clear_cookie())], Redirect::to(&to)).into_response();
    }

    Redirect::to(&to).into_response()
}

#[derive(Deserialize)]
pub(super) struct LoginQuery {
    next: Option<String>,
}

pub(super) async fn ui_login_page(Query(query): Query<LoginQuery>) -> Html<String> {
    ui::login(
        login::safe_next(query.next.as_deref().unwrap_or_default()),
        None,
    )
}

#[derive(Deserialize)]
pub(super) struct LoginForm {
    token: String,
    next: Option<String>,
}

/// Checks the token as a bearer token is checked, then keeps it in the login cookie
pub(super) async fn ui_login(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    let next = login::safe_next(form.next.as_deref().unwrap_or_default()).to_string();
    let ip = addr.ip();
    if state.logins.blocked(ip, Instant::now()) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            ui::login(
                &next,
                Some("Too many failed logins. Wait a minute and try again."),
            ),
        )
            .into_response();
    }

    let token = form.token.trim().to_string();
    let checked = if login::cookie_safe(&token) {
        let state = state.clone();
        let token = token.clone();
        spawn_blocking(move || token_caller(&state, &token))
            .await
            .unwrap_or_else(|err| {
                eprintln!("ui login: {err}");
                Err(ApiError::internal())
            })
    } else {
        Err(ApiError::unauthorized())
    };
    match checked {
        Ok(_) => {}
        Err(err) if err.0 == StatusCode::UNAUTHORIZED => {
            state.logins.failed(ip, Instant::now());
            return (
                StatusCode::UNAUTHORIZED,
                ui::login(&next, Some("That token is not valid.")),
            )
                .into_response();
        }
        Err(err) => return err.into_response(),
    }

    let forwarded_https = from_proxy(&state, Some(ip))
        && headers
            .get(FORWARDED_PROTO)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("https"));
    let transport = if forwarded_https || login::sent_over_https(&headers) {
        Transport::Https
    } else {
        Transport::Plain
    };
    (
        [(SET_COOKIE, login::set_cookie(&token, transport))],
        Redirect::to(&next),
    )
        .into_response()
}

pub(super) async fn ui_logout() -> Response {
    (
        [(SET_COOKIE, login::clear_cookie())],
        Redirect::to(LOGIN_PATH),
    )
        .into_response()
}

fn warn_remote_user_dropped() {
    let mut last = REMOTE_USER_WARNED
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if last.is_some_and(|at| at.elapsed() < REMOTE_USER_WARN_EVERY) {
        return;
    }

    *last = Some(Instant::now());
    eprintln!(
        "warn: dropped a Remote-User header, no proxy is trusted to set it. List the proxy under [ui] remote_user_proxies in brain.toml to log in through it"
    );
}

pub(super) enum UiCreds {
    Token(String),
    RemoteUser(String),
}

pub(super) fn ui_creds(headers: &HeaderMap) -> Result<UiCreds, ApiError> {
    if let Some(token) = bearer(headers).or_else(|| login::token(headers)) {
        return Ok(UiCreds::Token(token.to_string()));
    }
    if let Some(user) = headers
        .get(REMOTE_USER)
        .and_then(|value| value.to_str().ok())
    {
        let user = user.trim();
        if !user.is_empty() {
            return Ok(UiCreds::RemoteUser(user.to_string()));
        }
    }
    Err(ApiError::unauthorized())
}

pub(super) fn ui_access(state: &AppState, creds: &UiCreds) -> Result<Access, ApiError> {
    match creds {
        // The UI keeps its 403 for a client with no grants, since no spool reads its answers
        UiCreds::Token(token) => Ok(token_caller(state, token)?.access),
        UiCreds::RemoteUser(user) => {
            let acl = state.acl.read().unwrap_or_else(PoisonError::into_inner);
            Ok(acl.access_for(user))
        }
    }
}

pub(super) fn bearer_token(headers: &HeaderMap) -> Result<String, ApiError> {
    bearer(headers)
        .map(str::to_string)
        .ok_or_else(ApiError::unauthorized)
}

pub(super) async fn mcp_auth(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    let Some(token) = bearer(req.headers()).map(str::to_string) else {
        return ApiError::unauthorized().into_response();
    };
    let caller = spawn_blocking(move || caller(&state, &token)).await;
    match caller {
        Ok(Ok(caller)) => {
            req.extensions_mut().insert(caller);
            next.run(req).await
        }
        Ok(Err(err)) => err.into_response(),
        Err(err) => {
            eprintln!("mcp auth: {err}");
            ApiError::internal().into_response()
        }
    }
}

pub(super) fn authed(state: &AppState, token: &str) -> Result<Access, ApiError> {
    Ok(caller(state, token)?.access)
}

/**
 * The caller of an `/api` or `/mcp` request. A valid token whose client has no grant at all
 * gets 401: an empty or broken `acl.toml` refuses every request, and a 403 there would tell the
 * spool that each write was judged and refused, so it would move the whole queue to `rejected/`
 **/
pub(super) fn caller(state: &AppState, token: &str) -> Result<Caller, ApiError> {
    let caller = token_caller(state, token)?;
    if caller.access.has_read() {
        Ok(caller)
    } else {
        Err(ApiError::unauthorized())
    }
}

/// The client a token names and its grants, which can be none
fn token_caller(state: &AppState, token: &str) -> Result<Caller, ApiError> {
    // Hashes compare in time that tells nothing about the token, as the `tokens` lookup does
    let hash = token::hash(token);
    if hash == *state.local_token_hash {
        return Ok(Caller {
            client: LOCAL_CLIENT.to_string(),
            access: Access::all(),
        });
    }
    let trusted = &state.config.server.trusted_networks;
    if let Some(ip) = net_client(trusted, &state.net_token_hash, token) {
        let acl = state.acl.read().unwrap_or_else(PoisonError::into_inner);
        // An acl file that appeared since `trusted_gate` looked ends simple mode for this request too
        if !acl.is_open() {
            return Err(ApiError::unauthorized());
        }

        let client = format!("{NET_CLIENT}{ip}");
        let access = acl.access_for(&client);
        return Ok(Caller { client, access });
    }
    let client = token::find_client(&state.config, &state.writer, &hash).map_err(|err| {
        eprintln!("auth: {err:#}");
        ApiError::internal()
    })?;
    let Some(client) = client else {
        return Err(ApiError::unauthorized());
    };
    let acl = state.acl.read().unwrap_or_else(PoisonError::into_inner);
    let access = acl.access_for(&client);
    Ok(Caller { client, access })
}

/**
 * The address in the value `trusted_gate` gives a trusted caller, `<secret>@<address>`. Only the
 * gate makes it, so with no trusted network the secret opens nothing, and the part after the `@`
 * must be an address, since it becomes the client name
 **/
pub(super) fn net_client(trusted: &[Net], secret_hash: &str, token: &str) -> Option<IpAddr> {
    if trusted.is_empty() {
        return None;
    }

    let (secret, ip) = token.rsplit_once('@')?;
    let ip = ip.parse::<IpAddr>().ok()?;
    (token::hash(secret) == secret_hash).then_some(ip)
}

/// The client name of the owner token in `server.json`
pub(super) const LOCAL_CLIENT: &str = "local";

/// Starts the client name of a caller on a trusted network, then its address, as in
/// `net:100.101.102.103`. A token's client name cannot hold a `:`
const NET_CLIENT: &str = "net:";

pub(super) fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let token = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))?;
    let token = token.trim();
    if token.is_empty() { None } else { Some(token) }
}
