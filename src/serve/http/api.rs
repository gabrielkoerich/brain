use std::sync::PoisonError;

use anyhow::Result;
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::header::CONTENT_LENGTH;
use axum::http::{HeaderMap, StatusCode};
use axum::{Json, body};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::auth::{
    LOCAL_CLIENT, UiCreds, authed, bearer, bearer_token, caller, trusted_client, ui_access,
};
use super::{ApiError, AppState, classify};
use crate::read::context::{SessionActivity, SessionContext, load_with};
use crate::read::search::trace::TOP;
use crate::read::search::{Note, Part, SearchResponse, search_with};
use crate::store::acl::Access;
use crate::store::db::Written;
use crate::store::filters::{Ask, Asker, Filters, QUERY_VECTOR_WAIT};
use crate::store::jobs::HealthReport;
use crate::text::operators::DocFilter;
use crate::upkeep::learn::Pushers;
use crate::vault::capture::{Capture, Captured};
use crate::vault::session::{Push, PushResult, Seen};
use crate::vault::write::{Approve, Edit, Forget, Handoff, LOST, MemoryFile, Remember};
use crate::{
    read::{context, search},
    serve::token,
    store::sqlite,
    vault::{capture, inbox, session, write},
};

const MAX_LIMIT: usize = 50;

#[derive(Deserialize)]
pub(super) struct ContextParams {
    project: String,
    /// The session that is starting, which Recent sessions leaves out
    #[serde(default)]
    session: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ActivityParams {
    project: String,
    session: String,
}

#[derive(Deserialize)]
pub(super) struct SearchParams {
    q: String,
    scope: Option<String>,
    project: Option<String>,
    source: Option<String>,
    #[serde(rename = "type")]
    doc_type: Option<String>,
    status: Option<String>,
    boost_project: Option<String>,
    limit: Option<usize>,
    rerank: Option<bool>,
    detail: Option<String>,
    /// Asks for the search trace, which only the owner's token gets
    trace: Option<bool>,
}

pub(super) fn health_report(state: &AppState) -> Result<HealthReport> {
    let conn = sqlite::open_reader(&state.config.index_db())?;
    let personal = sqlite::open_reader(&state.config.personal_db())?;
    let mut report =
        state
            .writer
            .health_report(&conn, &personal, &state.config.data_dir, &state.indexing)?;
    report.jobs.entry("distill".into()).or_default().queued =
        Some(u64::try_from(state.distill.len())?);
    if state
        .acl
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .is_open()
    {
        report.access = "simple";
    }

    Ok(report)
}

/// `token` is the one field that depends on who asks, and it says only whether that caller needs one
pub(super) async fn health(
    State(state): State<AppState>,
    req: Request,
) -> Result<Json<HealthReport>, ApiError> {
    let trusted = trusted_client(&state, &req).is_some();
    let mut report = spawn_blocking(move || health_report(&state))
        .await
        .map_err(|err| {
            eprintln!("health: {err}");
            ApiError::internal()
        })?
        .map_err(classify)?;
    if trusted {
        report.token = "optional";
    }

    Ok(Json(report))
}

/// The caller's client name, so the CLI checks a token without a search that waits or logs a query
pub(super) async fn whoami(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let token = bearer_token(&headers)?;
    if token::hash(&token) == *state.local_token_hash {
        return Ok(Json(serde_json::json!({ "client": LOCAL_CLIENT })));
    }

    let client = spawn_blocking(move || caller(&state, &token))
        .await
        .map_err(|err| {
            eprintln!("whoami: {err}");
            ApiError::internal()
        })??
        .client;
    Ok(Json(serde_json::json!({ "client": client })))
}

pub(super) async fn search(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<SearchParams>,
) -> Result<Json<SearchResponse>, ApiError> {
    let Some(token) = bearer(&headers).map(str::to_string) else {
        return Err(ApiError::unauthorized());
    };
    let limit = params.limit.unwrap_or(10).clamp(1, MAX_LIMIT);
    let detailed = search::detailed(params.detail.as_deref(), limit).map_err(classify)?;
    let filters = Filters {
        hide_agents: Vec::new(),
        reviews: false,
        scope: params.scope,
        project: params.project,
        source: params.source,
        doc_type: params.doc_type,
        status: params.status,
        boost_project: params.boost_project,
        limit,
        rerank: params.rerank.unwrap_or(true),
        ops: DocFilter::default(),
        evidence: true,
        vector_wait: QUERY_VECTOR_WAIT,
        detailed,
        debug: Ask {
            rows: None,
            lists: None,
            caller: Asker::Http,
        },
    };
    let query = params.q;
    let traced = params.trace.unwrap_or(false);
    let hits = spawn_blocking(move || {
        let access = authed(&state, &token)?;
        let mut filters = filters;
        // The trace names rows of every list, so only the owner reads it
        if traced && access.is_owner() {
            filters.debug.rows = Some(TOP);
        }
        search_with(&state.config, &state.writer, &query, &filters, &access).map_err(classify)
    })
    .await
    .map_err(|err| {
        eprintln!("search: {err}");
        ApiError::internal()
    })??;
    Ok(Json(hits))
}

/// Appends to today's note or drops a note in the inbox, for the CLI, Raycast and Shortcuts
pub(super) async fn api_capture(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<Capture>,
) -> Result<Json<Captured>, ApiError> {
    let token = bearer_token(&headers)?;
    let captured = spawn_blocking(move || {
        let caller = caller(&state, &token)?;
        let key = req.idempotency_key.clone();
        let result = write::once(
            &state.config,
            &state.writer,
            &caller.client,
            key.as_deref(),
            "capture",
            |key| {
                let captured =
                    capture::capture(&state.config, &state.writer, &caller.access, &req, key)?;
                Ok(serde_json::to_string(&captured)?)
            },
        )
        .map_err(classify)?;
        // The capture ran and its path was lost, and the client only needs to know it landed
        if result == LOST {
            return Ok(Captured {
                target: req.target,
                path: String::new(),
            });
        }

        serde_json::from_str(&result).map_err(|_| ApiError::internal())
    })
    .await
    .map_err(|err| {
        eprintln!("capture: {err}");
        ApiError::internal()
    })??;
    Ok(Json(captured))
}

pub(super) async fn context(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<ContextParams>,
) -> Result<Json<SessionContext>, ApiError> {
    let Some(token) = bearer(&headers).map(str::to_string) else {
        return Err(ApiError::unauthorized());
    };
    let ctx = spawn_blocking(move || {
        let access = authed(&state, &token)?;
        let session = params.session.as_deref().filter(|id| !id.is_empty());
        load_with(
            &state.config,
            &state.writer,
            &params.project,
            session,
            &access,
        )
        .map_err(classify)
    })
    .await
    .map_err(|err| {
        eprintln!("context: {err}");
        ApiError::internal()
    })??;
    Ok(Json(ctx))
}

/// The project's handoff note, or JSON null when it has none
pub(super) async fn handoff_read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<ContextParams>,
) -> Result<Json<Option<Note>>, ApiError> {
    let token = bearer_token(&headers)?;
    let note = spawn_blocking(move || {
        let access = authed(&state, &token)?;
        context::handoff(&state.config, &state.writer, &params.project, &access).map_err(classify)
    })
    .await
    .map_err(|err| {
        eprintln!("handoff: {err}");
        ApiError::internal()
    })??;
    Ok(Json(note))
}

pub(super) async fn session_activity(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<ActivityParams>,
) -> Result<Json<SessionActivity>, ApiError> {
    let token = bearer_token(&headers)?;
    let activity = spawn_blocking(move || {
        let access = authed(&state, &token)?;
        context::session_activity(&state.config, &params.project, &params.session, &access)
            .map_err(classify)
    })
    .await
    .map_err(|err| {
        eprintln!("session-activity: {err}");
        ApiError::internal()
    })??;
    Ok(Json(activity))
}

#[derive(Deserialize)]
pub(super) struct DocParams {
    section: Option<String>,
    lines: Option<String>,
    turns: Option<String>,
}

pub(super) async fn doc(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(params): Query<DocParams>,
) -> Result<Json<Note>, ApiError> {
    let Some(token) = bearer(&headers).map(str::to_string) else {
        return Err(ApiError::unauthorized());
    };
    let note = spawn_blocking(move || {
        let access = authed(&state, &token)?;
        let part = Part {
            section: params.section.as_deref(),
            lines: params.lines.as_deref(),
            turns: params.turns.as_deref(),
        };
        search::get_part(&state.config, &state.writer, &id, part, &access).map_err(classify)
    })
    .await
    .map_err(|err| {
        eprintln!("get: {err}");
        ApiError::internal()
    })??;
    Ok(Json(note))
}

async fn run_write(
    state: AppState,
    token: String,
    op: &'static str,
    job: impl FnOnce(&AppState, &Access) -> Result<Written> + Send + 'static,
) -> Result<Json<Written>, ApiError> {
    let written = spawn_blocking(move || {
        let access = authed(&state, &token)?;
        job(&state, &access).map_err(classify)
    })
    .await
    .map_err(|err| {
        eprintln!("{op}: {err}");
        ApiError::internal()
    })??;
    Ok(Json(written))
}

pub(super) async fn remember_note(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<Remember>,
) -> Result<Json<Written>, ApiError> {
    let token = bearer_token(&headers)?;
    run_write(state, token, "remember", move |state, access| {
        write::remember(&state.writer, access, req)
    })
    .await
}

pub(super) async fn edit_note(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<Edit>,
) -> Result<Json<Written>, ApiError> {
    let token = bearer_token(&headers)?;
    run_write(state, token, "edit", move |state, access| {
        write::edit(&state.writer, access, req)
    })
    .await
}

pub(super) async fn forget_note(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<Forget>,
) -> Result<Json<Written>, ApiError> {
    let token = bearer_token(&headers)?;
    run_write(state, token, "forget", move |state, access| {
        write::forget(&state.writer, access, req)
    })
    .await
}

pub(super) async fn handoff_note(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<Handoff>,
) -> Result<Json<Written>, ApiError> {
    let token = bearer_token(&headers)?;
    run_write(state, token, "handoff", move |state, access| {
        write::handoff(&state.writer, access, req)
    })
    .await
}

pub(super) async fn memory_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<MemoryFile>,
) -> Result<Json<Written>, ApiError> {
    let token = bearer_token(&headers)?;
    run_write(state, token, "memory", move |state, access| {
        write::memory(&state.writer, access, req)
    })
    .await
}

pub(super) async fn approve_rule(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<Approve>,
) -> Result<Json<Written>, ApiError> {
    let token = bearer_token(&headers)?;
    run_write(state, token, "approve", move |state, access| {
        write::approve(&state.writer, access, req)
    })
    .await
}

fn collect_access(access: &Access) -> Result<(), ApiError> {
    if access.has_admin() {
        Ok(())
    } else {
        Err(ApiError::forbidden())
    }
}

#[derive(Deserialize)]
pub(super) struct SessionsQuery {
    /// One `agent:id`, so a push of one transcript does not list every session
    id: Option<String>,
}

pub(super) async fn list_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<SessionsQuery>,
) -> Result<Json<Vec<Seen>>, ApiError> {
    let token = bearer_token(&headers)?;
    let rows = spawn_blocking(move || {
        let access = authed(&state, &token)?;
        collect_access(&access)?;
        match query.id {
            Some(id) => session::list_one(&state.config, &id).map_err(classify),
            None => session::list_state(&state.config).map_err(classify),
        }
    })
    .await
    .map_err(|err| {
        eprintln!("sessions: {err}");
        ApiError::internal()
    })??;
    Ok(Json(rows))
}

pub(super) async fn put_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<Push>,
) -> Result<Json<PushResult>, ApiError> {
    let token = bearer_token(&headers)?;
    let result = spawn_blocking(move || {
        let access = authed(&state, &token)?;
        collect_access(&access)?;
        let (agent, id) = (req.agent.clone(), req.id.clone());
        // Read before the push lands, since the queue knows who pushes now
        let before = if session::is_stored(&state.config, &agent, &id) {
            Pushers::Forgotten
        } else {
            Pushers::Known
        };
        let result =
            session::receive_as(&state.config, &state.writer, &access, req).map_err(classify)?;
        // A configured agent pushes a stream of its own, such as screen text, and no coding session.
        // Distilling it would write learnings and could replace a project's handoff
        if result.written && state.config.session_agent(&agent).is_none() {
            state.distill.push(&agent, &id, access, before);
        }

        Ok(result)
    })
    .await
    .map_err(|err| {
        eprintln!("sessions: {err}");
        ApiError::internal()
    })??;
    Ok(Json(result))
}

#[derive(Deserialize)]
pub(super) struct DistillReq {
    agent: String,
    id: String,
}

#[derive(Serialize)]
pub(super) struct DistillQueued {
    queued: bool,
}

/// `brain save` asks for its session here after the push, which covers a job lost to a restart
pub(super) async fn queue_distill(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<DistillReq>,
) -> Result<Json<DistillQueued>, ApiError> {
    let token = bearer_token(&headers)?;
    let queued = spawn_blocking(move || {
        let access = authed(&state, &token)?;
        collect_access(&access)?;
        // Nothing is queued for a configured agent, whose sessions are never distilled
        if state.config.session_agent(&req.agent).is_some() {
            return Ok(false);
        }

        session::check_stored(&state.config, &access, &req.agent, &req.id).map_err(classify)?;
        state
            .distill
            .push_if_new(&state.writer, &req.agent, &req.id, access)
            .map_err(classify)
    })
    .await
    .map_err(|err| {
        eprintln!("distill: {err}");
        ApiError::internal()
    })??;
    Ok(Json(DistillQueued { queued }))
}

#[derive(Serialize)]
pub(super) struct Stored {
    name: String,
}

pub(super) fn inbox_access(access: &Access) -> Result<(), ApiError> {
    if access.allows_write("global", None) {
        Ok(())
    } else {
        Err(ApiError::forbidden())
    }
}

pub(super) async fn put_inbox(
    State(state): State<AppState>,
    req: Request,
) -> Result<Json<Stored>, ApiError> {
    let creds = UiCreds::Token(bearer_token(req.headers())?);
    store_inbox(state, creds, req).await
}

/// The raw body is the file and `x-filename` is its percent-encoded name
pub(super) async fn store_inbox(
    state: AppState,
    creds: UiCreds,
    req: Request,
) -> Result<Json<Stored>, ApiError> {
    let name = req
        .headers()
        .get("x-filename")
        .and_then(|value| value.to_str().ok())
        .and_then(inbox::safe_name);
    let max = state.config.upload.max_bytes;
    let auth = {
        let state = state.clone();
        spawn_blocking(move || inbox_access(&ui_access(&state, &creds)?))
            .await
            .map_err(|err| {
                eprintln!("inbox: {err}");
                ApiError::internal()
            })?
    };
    auth?;
    let name = name.ok_or_else(ApiError::bad_request)?;
    let too_big = || ApiError(StatusCode::PAYLOAD_TOO_LARGE, "file too large".into());
    let declared = req
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if declared.is_some_and(|len| len > max) {
        return Err(too_big());
    }
    let limit = usize::try_from(max).unwrap_or(usize::MAX);
    let bytes = body::to_bytes(req.into_body(), limit)
        .await
        .map_err(|_| too_big())?;
    let stored =
        spawn_blocking(move || inbox::store_upload(&state.config, &name, &bytes).map_err(classify))
            .await
            .map_err(|err| {
                eprintln!("inbox: {err}");
                ApiError::internal()
            })??;
    Ok(Json(Stored { name: stored }))
}
