mod admin;
mod api;
mod auth;
mod pages;
mod remote;
#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, PoisonError, RwLock, mpsc};
use std::time::{Duration, Instant};
use std::{fs, io, thread};

use anyhow::{Context, Result, bail};
use axum::extract::{DefaultBodyLimit, Request};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get, post};
use axum::{Json, Router, middleware};
use tokio::net::TcpListener;
use tokio::runtime::{Builder, Runtime};
#[cfg(unix)]
use tokio::signal;
#[cfg(unix)]
use tokio::signal::unix;
#[cfg(unix)]
use tokio::signal::unix::SignalKind;
use tokio::sync::oneshot;
use tokio::sync::oneshot::{Receiver, Sender};

pub use self::admin::{DayReq, DecayReq, EvalReq, ForgetSourceReq, RestoreReq};
use self::admin::{
    admin_consolidate, admin_decay, admin_eval, admin_forget_source, admin_lint, admin_purge,
    admin_relink, admin_restore,
};
use self::api::{
    api_capture, approve_rule, context, doc, edit_note, forget_note, handoff_note, handoff_read,
    health, list_sessions, memory_file, put_inbox, put_session, queue_distill, remember_note,
    search, session_activity, whoami,
};
use self::auth::{
    LOGIN_PATH, LOGOUT_PATH, log_refused, mcp_auth, remote_user_gate, trusted_gate, trusted_notice,
    ui_gate, ui_login, ui_login_page, ui_logout,
};
use self::pages::{
    ui_block, ui_calc_wasm, ui_capture, ui_capture_page, ui_complete, ui_create, ui_css, ui_delete,
    ui_doc, ui_edit, ui_eval, ui_file, ui_font, ui_home, ui_inbox, ui_js, ui_new, ui_preview,
    ui_project, ui_projects, ui_recent, ui_rename, ui_reviews, ui_save, ui_status, ui_tag, ui_tags,
    ui_task, ui_tasks, ui_today, ui_today_create, ui_tree, ui_upload,
};
pub use self::remote::{
    LocalServer, live_local_server, local_server, remote_admin, remote_context, remote_get,
    remote_get_within, remote_handoff, remote_post, remote_search, remote_search_within,
    remote_session_activity, remote_write,
};
use self::remote::{local_server_path, local_url, write_local_server};
use crate::config::Config;
use crate::serve::login::Limiter;
use crate::store::acl::{Acl, AclDeny};
use crate::store::db::Writer;
use crate::store::errors::{BadQuery, DocMissing};
use crate::upkeep::learn::{Budget, Distiller, Queue, Service};
use crate::vault::session::{BRAIN_HEADER, BadPush, PushConflict};
use crate::vault::task::TaskStale;
use crate::vault::write::{Conflict, WriteDeny};
use crate::{
    serve::{mcp, token},
    store::catalog,
    upkeep::{ingest, nightly, watch},
};

/// Each blocking thread keeps up to two warm readers, so this bounds their page cache
const MAX_BLOCKING: usize = 32;

/// How long an idle blocking thread lives. Its warm readers, their page cache and their prepared
/// statements die with it, and tokio's 10 s made a search a minute open and prepare them all again
const BLOCKING_KEEP_ALIVE: Duration = Duration::from_hours(1);

struct ApiError(StatusCode, Cow<'static, str>);

impl ApiError {
    fn unauthorized() -> Self {
        Self(StatusCode::UNAUTHORIZED, "unauthorized".into())
    }

    fn forbidden() -> Self {
        Self(StatusCode::FORBIDDEN, "forbidden".into())
    }

    fn not_found() -> Self {
        Self(StatusCode::NOT_FOUND, "not found".into())
    }

    fn bad_request() -> Self {
        Self(StatusCode::BAD_REQUEST, "bad request".into())
    }

    fn internal() -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, "internal error".into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "callers hand the error over with map_err"
)]
fn classify(err: anyhow::Error) -> ApiError {
    if err.downcast_ref::<AclDeny>().is_some() || err.downcast_ref::<WriteDeny>().is_some() {
        return ApiError::forbidden();
    }
    if err.downcast_ref::<Conflict>().is_some()
        || err.downcast_ref::<TaskStale>().is_some()
        || err.downcast_ref::<PushConflict>().is_some()
    {
        return ApiError(StatusCode::CONFLICT, "conflict".into());
    }
    if err.downcast_ref::<DocMissing>().is_some() {
        return ApiError::not_found();
    }
    if let Some(bad) = err.downcast_ref::<BadQuery>() {
        return ApiError(StatusCode::BAD_REQUEST, bad.0.clone().into());
    }
    if err.downcast_ref::<BadPush>().is_some() {
        return ApiError::bad_request();
    }
    eprintln!("request: {err:#}");
    ApiError::internal()
}

#[derive(Clone)]
struct AppState {
    config: Config,
    writer: Writer,
    acl: Arc<RwLock<Acl>>,
    indexing: Arc<AtomicBool>,
    distill: Queue,
    /// The hash of this process's owner token, which `server.json` holds for the CLI on this host
    local_token_hash: Arc<str>,
    /// A secret of this process. `trusted_gate` sends it for a caller on a trusted network, so
    /// every route resolves that caller where it resolves a token
    net_token: Arc<str>,
    net_token_hash: Arc<str>,
    logins: Arc<Limiter>,
}

pub struct Server {
    addr: SocketAddr,
    stop: Option<Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
    local_file: Option<PathBuf>,
}

impl Server {
    pub fn base(&self) -> String {
        format!("http://{}", self.addr)
    }
}

fn join_within(thread: thread::JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !thread.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    if thread.is_finished() {
        let _ = thread.join();
    } else {
        eprintln!("server thread did not stop");
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(path) = self.local_file.take() {
            let _ = fs::remove_file(path);
        }
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            join_within(thread, Duration::from_secs(5));
        }
    }
}

pub fn serve(config: Config, writer: Writer, acl_path: &Path, listen: SocketAddr) -> Result<()> {
    // Pages render links unresolved until this load lands, it never holds up the bind
    catalog::warm(&config);
    let indexing = Arc::new(AtomicBool::new(true));
    let distiller: Arc<dyn Distiller> = Arc::new(Budget::from_config(&config));
    let server = spawn_with(
        config.clone(),
        writer.clone(),
        acl_path,
        listen,
        Arc::clone(&indexing),
        Some(distiller),
    )?;
    eprintln!("listening on {}", server.base());
    if config.search.warm_embedder
        && let Err(err) = writer.warm_embedder()
    {
        eprintln!("warm embedder: {err:#}");
    }
    let ingest_thread =
        initial_ingest(config.clone(), writer.clone(), Arc::clone(&indexing), || {});
    let (nightly_stop_tx, nightly_stop_rx) = mpsc::channel();
    let nightly_thread = nightly::spawn(
        config.clone(),
        writer.clone(),
        Arc::clone(&indexing),
        nightly_stop_rx,
    );
    let (watch_stop_tx, watch_stop_rx) = mpsc::channel();
    let watch_config = config;
    let watch_writer = writer.clone();
    let watch_indexing = indexing;
    let watch_thread = thread::spawn(move || {
        if let Err(err) = watch::watch(
            &watch_config,
            &watch_writer,
            &watch_stop_rx,
            Some(&watch_indexing),
        ) {
            eprintln!("watch: {err:#}");
        }
    });
    if let Err(err) = wait_for_stop() {
        eprintln!("signal: {err:#}");
    }
    // First, so an admin request answers at once and the jobs end at their next batch
    writer.close();
    drop(server);
    let _ = nightly_stop_tx.send(());
    let _ = watch_stop_tx.send(());
    // Join the watcher first. It holds a writer clone, and dropping the original joins the thread
    let _ = watch_thread.join();
    finish([ingest_thread, nightly_thread], writer);
    Ok(())
}

/// How long shutdown waits for a closed job to reach its next batch and drop its writer clone
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

/// How long shutdown then waits for the writer and rerank threads to drop their models
const STOP_WAIT: Duration = Duration::from_secs(2);

/**
 * The first ingest, a nightly job or an admin request that still runs holds a writer clone.
 * `close` ends a job at its next batch, so wait for that a moment. Then stop the writer and
 * rerank threads even if a clone lives, so both models are dropped before the process exits
 **/
fn finish(threads: [thread::JoinHandle<()>; 2], writer: Writer) {
    let deadline = Instant::now() + SHUTDOWN_WAIT;
    while !writer.sole() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    for thread in threads {
        if thread.is_finished() {
            let _ = thread.join();
        }
    }
    if !writer.shutdown(STOP_WAIT) {
        // A thread is still inside ONNX Runtime, and a normal exit would run its static destructors under it
        let _ = Write::flush(&mut io::stdout());
        let _ = Write::flush(&mut io::stderr());
        // SAFETY: `_exit` takes a plain status and has no preconditions
        unsafe { libc::_exit(0) }
    }
}

/// Runs the first ingest off the request path. `indexing` stays true until `after` returns
fn initial_ingest(
    config: Config,
    writer: Writer,
    indexing: Arc<AtomicBool>,
    after: impl FnOnce() + Send + 'static,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        match ingest::ingest(&config, &writer) {
            Ok(stats) => eprintln!(
                "ingest: {} upserted, {} skipped, {} deleted",
                stats.upserted, stats.skipped, stats.deleted
            ),
            Err(err) => eprintln!("ingest: {err:#}"),
        }
        after();
        indexing.store(false, Ordering::SeqCst);
    })
}

pub fn spawn(
    config: Config,
    writer: Writer,
    acl_path: &Path,
    listen: SocketAddr,
) -> Result<Server> {
    load_catalog(&config);
    spawn_with(
        config,
        writer,
        acl_path,
        listen,
        Arc::new(AtomicBool::new(false)),
        None,
    )
}

/// `serve` loads the catalog behind the bind, these embedded servers load it first, so a page
/// right after the start resolves its links
fn load_catalog(config: &Config) {
    if let Err(err) = catalog::get(config) {
        eprintln!("link catalog: {err:#}");
    }
}

/// `spawn` with a distiller, so pushed sessions turn into learnings and a handoff
pub fn spawn_distilling(
    config: Config,
    writer: Writer,
    acl_path: &Path,
    listen: SocketAddr,
    distiller: Arc<dyn Distiller>,
) -> Result<Server> {
    load_catalog(&config);
    spawn_with(
        config,
        writer,
        acl_path,
        listen,
        Arc::new(AtomicBool::new(false)),
        Some(distiller),
    )
}

fn spawn_with(
    config: Config,
    writer: Writer,
    acl_path: &Path,
    listen: SocketAddr,
    indexing: Arc<AtomicBool>,
    distiller: Option<Arc<dyn Distiller>>,
) -> Result<Server> {
    let acl_path = acl_path.to_path_buf();
    let (ready_tx, ready_rx) = mpsc::channel();
    let (stop_tx, stop_rx) = oneshot::channel();
    // Without a distiller the jobs only wait, as when no model may run
    let distill = Service::start(&config, &writer, distiller);
    let local_token: Arc<str> = token::random_token()?.into();
    let local_path = local_server_path(&config);
    let background = Background {
        indexing,
        distill,
        local_token: Arc::clone(&local_token),
        net_token: token::random_token()?.into(),
    };
    let thread = thread::spawn(move || {
        server_thread(
            config, writer, acl_path, listen, background, stop_rx, ready_tx,
        );
    });
    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(addr)) => {
            let mut server = Server {
                addr,
                stop: Some(stop_tx),
                thread: Some(thread),
                local_file: None,
            };
            let local = LocalServer {
                url: local_url(addr),
                token: local_token.to_string(),
            };
            write_local_server(&local_path, &local)?;
            server.local_file = Some(local_path);
            Ok(server)
        }
        Ok(Err(err)) => {
            join_within(thread, Duration::from_secs(5));
            Err(err)
        }
        Err(_) => {
            drop(stop_tx);
            join_within(thread, Duration::from_secs(5));
            bail!("server did not start");
        }
    }
}

/// What the server thread shares with the work that runs beside it
struct Background {
    indexing: Arc<AtomicBool>,
    distill: Service,
    local_token: Arc<str>,
    net_token: Arc<str>,
}

fn server_thread(
    config: Config,
    writer: Writer,
    acl_path: PathBuf,
    listen: SocketAddr,
    background: Background,
    stop_rx: Receiver<()>,
    ready_tx: mpsc::Sender<Result<SocketAddr>>,
) {
    let Background {
        indexing,
        distill,
        local_token,
        net_token,
    } = background;
    let acl = match Acl::load(&acl_path) {
        Ok(acl) => acl,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };
    if acl.is_open() {
        eprintln!(
            "acl: no acl file, so every valid token has full access. Create {} to give each client its own grants",
            acl_path.display()
        );
    }
    for line in trusted_notice(&config, &acl) {
        eprintln!("{line}");
    }

    let acl = Arc::new(RwLock::new(acl));
    let (acl_stop_tx, acl_stop_rx) = mpsc::channel();
    let acl_thread = {
        let acl = Arc::clone(&acl);
        thread::spawn(move || watch_acl(&acl_path, &acl, &acl_stop_rx))
    };
    let rt = match server_runtime() {
        Ok(rt) => rt,
        Err(err) => {
            let _ = ready_tx.send(Err(err.into()));
            drop(acl_stop_tx);
            let _ = acl_thread.join();
            return;
        }
    };
    // Axum drops state copies, and dropping the writer that owns the thread joins it
    let state = AppState {
        config,
        writer: writer.clone(),
        acl,
        indexing,
        distill: distill.queue.clone(),
        local_token_hash: token::hash(&local_token).into(),
        net_token_hash: token::hash(&net_token).into(),
        net_token,
        logins: Arc::default(),
    };
    rt.block_on(async move {
        let listener = match TcpListener::bind(listen).await {
            Ok(listener) => listener,
            Err(err) => {
                let _ = ready_tx.send(Err(err.into()));
                return;
            }
        };
        let addr = match listener.local_addr() {
            Ok(addr) => addr,
            Err(err) => {
                let _ = ready_tx.send(Err(err.into()));
                return;
            }
        };
        if ready_tx.send(Ok(addr)).is_err() {
            return;
        }
        // The scrub steps between writer commands, so it starts once requests can be answered
        state.writer.scrub();
        let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
        if let Err(err) = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = stop_rx.await;
            })
            .await
        {
            eprintln!("server: {err:#}");
        }
    });
    // An admin job left on a blocking thread holds the runtime, so dropping it could wait for the job
    rt.shutdown_timeout(Duration::from_millis(500));
    drop(distill);
    drop(acl_stop_tx);
    let _ = acl_thread.join();
    drop(writer);
}

/**
 * Reloads the grants when the file changes. A file that is gone keeps the last grants, so access
 * never widens while the server runs. A file that appears ends simple mode even when it does not
 * parse, then every token is refused until it does
 **/
fn watch_acl(path: &Path, acl: &RwLock<Acl>, stop: &mpsc::Receiver<()>) {
    let mut seen = fs::read(path).ok();
    loop {
        match stop.recv_timeout(Duration::from_millis(200)) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {
                let next = fs::read(path).ok();
                if next == seen {
                    continue;
                }

                let Some(bytes) = next.clone() else {
                    seen = None;
                    eprintln!(
                        "acl: error: {} is gone, the server keeps the last grants it loaded",
                        path.display()
                    );
                    continue;
                };
                seen = next;
                let parsed = String::from_utf8(bytes)
                    .context("acl is not utf-8")
                    .and_then(|text| Acl::parse(&text));
                let mut acl = acl.write().unwrap_or_else(PoisonError::into_inner);
                match parsed {
                    Ok(parsed) => *acl = parsed,
                    Err(err) if acl.is_open() => {
                        eprintln!("acl: {err:#}. Every token is refused until the file parses");
                        *acl = Acl::closed();
                    }
                    Err(err) => eprintln!("acl: {err:#}"),
                }
            }
        }
    }
}

fn server_runtime() -> io::Result<Runtime> {
    Builder::new_current_thread()
        .max_blocking_threads(MAX_BLOCKING)
        .thread_keep_alive(BLOCKING_KEEP_ALIVE)
        .enable_all()
        .build()
}

fn wait_for_stop() -> Result<()> {
    let rt = Builder::new_current_thread()
        .enable_all()
        .build()
        .context("start signal runtime")?;
    rt.block_on(wait_for_stop_signal())
}

async fn wait_for_stop_signal() -> Result<()> {
    // Docker stop sends SIGTERM, ctrl-c is SIGINT
    #[cfg(unix)]
    {
        let mut term = unix::signal(SignalKind::terminate()).context("listen for SIGTERM")?;
        tokio::select! {
            result = signal::ctrl_c() => result.context("wait for SIGINT"),
            _ = term.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await.context("wait for ctrl-c")
}

/// Rendered archives reach 25 MB, and a turn is clipped but a session is not
const SESSION_BODY_LIMIT: usize = 64 * 1024 * 1024;

/**
 * The versions the API is served under. Each route below is registered once and mounted under every
 * prefix, so `/api/v1/x` and `/api/x` run the same handler. `/api/v1` is the documented one, and the
 * CLI, the hooks and the spool call `/api`
 **/
const API_PREFIXES: [&str; 2] = ["/api", "/api/v1"];

type Routes = Vec<(&'static str, MethodRouter<AppState>)>;

/// The public HTTP API, stable from v1. `the_public_api_is_pinned` holds the same list
fn public_api() -> Routes {
    vec![
        ("/search", get(search)),
        ("/whoami", get(whoami)),
        ("/docs/{id}", get(doc)),
        ("/context", get(context)),
        ("/remember", post(remember_note)),
        ("/edit", post(edit_note)),
        ("/forget", post(forget_note)),
        ("/handoff", get(handoff_read).post(handoff_note)),
        ("/inbox", post(put_inbox)),
        ("/capture", post(api_capture)),
    ]
}

/// The routes brain's own CLI and hooks call. Their bodies follow the CLI and may change
fn cli_api() -> Routes {
    vec![
        ("/memory", post(memory_file)),
        ("/session-activity", get(session_activity)),
        ("/rules/approve", post(approve_rule)),
        (
            "/sessions",
            get(list_sessions)
                .post(put_session)
                .layer(DefaultBodyLimit::max(SESSION_BODY_LIMIT)),
        ),
        ("/distill", post(queue_distill)),
    ]
}

/// The owner's upkeep routes, outside the public surface
fn admin_api() -> Routes {
    vec![
        ("/admin/decay", post(admin_decay)),
        ("/admin/consolidate", post(admin_consolidate)),
        ("/admin/lint", post(admin_lint)),
        ("/admin/restore", post(admin_restore)),
        ("/admin/forget-source", post(admin_forget_source)),
        ("/admin/relink", post(admin_relink)),
        ("/admin/purge", post(admin_purge)),
        ("/admin/eval", post(admin_eval)),
    ]
}

/// Mounts each route under every prefix of `API_PREFIXES`
fn mount_api(mut router: Router<AppState>) -> Router<AppState> {
    for (path, route) in public_api().into_iter().chain(cli_api()).chain(admin_api()) {
        for prefix in API_PREFIXES {
            router = router.route(&format!("{prefix}{path}"), route.clone());
        }
    }
    router
}

fn router(state: AppState) -> Router {
    let mcp = Router::new()
        .nest_service(
            "/mcp",
            mcp::service(state.config.clone(), state.writer.clone()),
        )
        .layer(middleware::from_fn_with_state(state.clone(), mcp_auth));
    mount_api(Router::new().merge(mcp))
        .route("/health", get(health))
        .route("/ui", get(ui_home))
        .route("/ui/", get(ui_home))
        .route("/ui/docs/{id}", get(ui_doc))
        .route("/ui/files/{*path}", get(ui_file))
        .route("/ui/eval", get(ui_eval))
        .route("/ui/status", get(ui_status))
        .route("/ui/projects", get(ui_projects))
        .route("/ui/projects/{name}", get(ui_project))
        .route("/ui/recent", get(ui_recent))
        .route("/ui/reviews", get(ui_reviews))
        .route("/ui/tasks", get(ui_tasks))
        .route("/ui/api/task", post(ui_task))
        .route("/ui/tags", get(ui_tags))
        .route("/ui/tags/{*tag}", get(ui_tag))
        .route("/ui/inbox", get(ui_inbox).post(ui_upload))
        .route("/ui/tree", get(ui_tree))
        .route("/ui/tree/today", get(ui_today).post(ui_today_create))
        .route("/ui/edit/{*path}", get(ui_edit))
        .route("/ui/new", get(ui_new))
        .route("/ui/capture", get(ui_capture_page))
        .route("/ui/api/capture", post(ui_capture))
        .route("/ui/api/save", post(ui_save))
        .route("/ui/api/create", post(ui_create))
        .route("/ui/api/rename", post(ui_rename))
        .route("/ui/api/delete", post(ui_delete))
        .route("/ui/api/preview", post(ui_preview))
        .route("/ui/api/block", post(ui_block))
        .route("/ui/api/complete", get(ui_complete))
        .route("/ui/assets/app.css", get(ui_css))
        .route("/ui/assets/app.js", get(ui_js))
        .route("/ui/assets/calc.wasm", get(ui_calc_wasm))
        .route("/ui/assets/fonts/{name}", get(ui_font))
        .route(LOGIN_PATH, get(ui_login_page).post(ui_login))
        .route(LOGOUT_PATH, post(ui_logout))
        .layer(middleware::from_fn_with_state(state.clone(), ui_gate))
        // Inside `remote_user_gate`, so a `Remote-User` it reads came from a listed proxy
        .layer(middleware::from_fn_with_state(state.clone(), log_refused))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            remote_user_gate,
        ))
        .layer(middleware::from_fn_with_state(state.clone(), trusted_gate))
        .with_state(state)
        .layer(middleware::from_fn(json_api_errors))
}

/**
 * The spool takes only an answer with `BRAIN_HEADER` as brain's, so every answer under `/api` and
 * on `/mcp` gets it here. The axum extractors, the body limit and the default 404 and 405 answer
 * with plain text or nothing, so each 4xx there also gets a JSON `error` body
 **/
async fn json_api_errors(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let api = path.starts_with("/api/") || path == "/mcp" || path.starts_with("/mcp/");
    let response = next.run(req).await;
    if !api {
        return response;
    }

    let json = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    let mut response = if json || !response.status().is_client_error() {
        response
    } else {
        let message = response
            .status()
            .canonical_reason()
            .unwrap_or("bad request")
            .to_lowercase();
        (
            response.status(),
            Json(serde_json::json!({ "error": message })),
        )
            .into_response()
    };
    response
        .headers_mut()
        .insert(BRAIN_HEADER, HeaderValue::from_static("1"));
    response
}
