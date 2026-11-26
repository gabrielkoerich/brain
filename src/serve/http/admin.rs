use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;
use tokio::time;

use super::auth::{bearer_token, caller};
use super::{ApiError, AppState};
use crate::store::errors::{BadQuery, DocMissing};
use crate::upkeep::decay::Options;
use crate::vault::purge::{PurgeReq, Refused};
use crate::vault::write::Conflict;
use crate::{
    eval,
    upkeep::{consolidate, decay, ingest, lint},
    vault::purge,
};

/// What `brain decay` sends when the server holds the writer
#[derive(Debug, Serialize, Deserialize)]
pub struct DecayReq {
    pub dry_run: bool,
    pub today: i64,
    pub repos: Option<PathBuf>,
}

/// What `brain consolidate` and `brain lint` send. Lint ignores `dry_run`
#[derive(Debug, Serialize, Deserialize)]
pub struct DayReq {
    #[serde(default)]
    pub dry_run: bool,
    pub today: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ForgetSourceReq {
    pub name: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RestoreReq {
    pub id: String,
}

/// The query file travels in the body, since the server may not see the CLI's files
#[derive(Debug, Serialize, Deserialize)]
pub struct EvalReq {
    pub name: String,
    pub queries: String,
}

/**
 * Runs a maintenance job through the server's writer for an owner token. The CLI runs these jobs
 * itself when no server holds the writer lock, and through here when one does. A failure answers
 * with its message, which only the owner reads
 **/
async fn run_admin<T: Serialize + Send + 'static>(
    state: AppState,
    headers: HeaderMap,
    job: &'static str,
    work: impl FnOnce(&AppState) -> Result<T> + Send + 'static,
) -> Response {
    run_admin_as(state, headers, job, move |state, _| work(state)).await
}

/// Like `run_admin`, with the client name of the token for a job that records who ran it
async fn run_admin_as<T: Serialize + Send + 'static>(
    state: AppState,
    headers: HeaderMap,
    job: &'static str,
    work: impl FnOnce(&AppState, &str) -> Result<T> + Send + 'static,
) -> Response {
    let token = match bearer_token(&headers) {
        Ok(token) => token,
        Err(err) => return err.into_response(),
    };
    let closing = state.writer.closing_flag();
    let work = spawn_blocking(move || {
        let caller = caller(&state, &token)?;
        if !caller.access.is_owner() {
            return Err(ApiError::forbidden());
        }

        Ok(work(&state, &caller.client))
    });
    // A stopping server answers now, so its graceful shutdown never waits for the job
    let result = tokio::select! {
        result = work => result,
        () = closed(closing) => {
            return (StatusCode::SERVICE_UNAVAILABLE, "brain is stopping").into_response();
        }
    };
    match result {
        Ok(Ok(Ok(out))) => Json(out).into_response(),
        Ok(Ok(Err(err))) => {
            eprintln!("{job}: {err:#}");
            let status = admin_status(&err);
            // The API turns a 4xx with a text body into a bare reason, and the owner needs the message
            if status.is_client_error() {
                return (
                    status,
                    Json(serde_json::json!({ "error": format!("{err:#}") })),
                )
                    .into_response();
            }
            (status, format!("{err:#}")).into_response()
        }
        Ok(Err(err)) => err.into_response(),
        Err(err) => {
            eprintln!("{job}: {err}");
            ApiError::internal().into_response()
        }
    }
}

/// The status of a failed owner job. Its body is the whole message, which only the owner reads
fn admin_status(err: &anyhow::Error) -> StatusCode {
    if err.downcast_ref::<Refused>().is_some() {
        return StatusCode::FORBIDDEN;
    }
    if err.downcast_ref::<Conflict>().is_some() {
        return StatusCode::CONFLICT;
    }
    if err.downcast_ref::<DocMissing>().is_some() {
        return StatusCode::NOT_FOUND;
    }
    if err.downcast_ref::<BadQuery>().is_some() {
        return StatusCode::BAD_REQUEST;
    }
    StatusCode::INTERNAL_SERVER_ERROR
}

async fn closed(flag: Arc<AtomicBool>) {
    while !flag.load(Ordering::SeqCst) {
        time::sleep(Duration::from_millis(100)).await;
    }
}

pub(super) async fn admin_decay(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<DecayReq>,
) -> Response {
    run_admin(state, headers, "decay", move |state| {
        let options = Options {
            dry_run: req.dry_run,
            today: req.today,
            repos: req.repos,
            scan: None,
        };
        decay::run(&state.writer, &state.config, &options)
    })
    .await
}

pub(super) async fn admin_consolidate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<DayReq>,
) -> Response {
    run_admin(state, headers, "consolidate", move |state| {
        let options = consolidate::Options {
            dry_run: req.dry_run,
            today: req.today,
        };
        consolidate::run(&state.writer, &state.config, options)
    })
    .await
}

pub(super) async fn admin_lint(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<DayReq>,
) -> Response {
    run_admin(state, headers, "lint", move |state| {
        lint::run(
            &state.writer,
            &state.config,
            lint::Options { today: req.today },
        )
    })
    .await
}

pub(super) async fn admin_restore(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<RestoreReq>,
) -> Response {
    run_admin(state, headers, "restore", move |state| {
        decay::restore(&state.writer, &req.id)
    })
    .await
}

pub(super) async fn admin_forget_source(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ForgetSourceReq>,
) -> Response {
    run_admin(state, headers, "forget-source", move |state| {
        ingest::forget_source(&state.config, &state.writer, &req.name)
    })
    .await
}

pub(super) async fn admin_purge(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<PurgeReq>,
) -> Response {
    run_admin_as(state, headers, "purge", move |state, client| {
        purge::run(&state.config, &state.writer, req, client)
    })
    .await
}

pub(super) async fn admin_relink(State(state): State<AppState>, headers: HeaderMap) -> Response {
    run_admin(state, headers, "relink", move |state| {
        ingest::relink(&state.config, &state.writer)
    })
    .await
}

pub(super) async fn admin_eval(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<EvalReq>,
) -> Response {
    run_admin(state, headers, "eval", move |state| {
        eval::run_text(&state.config, &state.writer, &req.name, &req.queries)
    })
    .await
}
