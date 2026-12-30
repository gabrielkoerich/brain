use std::fs;

use anyhow::{Error, Result};
use axum::Json;
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_ENCODING, CONTENT_SECURITY_POLICY, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::response::{Html, Redirect, Response};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::api::{Stored, health_report, inbox_access, store_inbox};
use super::auth::{ui_access, ui_creds};
use super::{ApiError, AppState, classify};
use crate::read::search::{get_with, search_with, similar_with};
use crate::read::since::SINCE_LIMIT;
use crate::serve::ui::{CaptureForm, Lines, NoteView, Side, UiFilters, Vectors};
use crate::store::acl::Access;
use crate::store::errors::{BadQuery, DocMissing, Exists};
use crate::store::filters::{Ask, Asker, Filters};
use crate::vault::capture::Capture;
use crate::vault::edit::Stale;
use crate::vault::task::Filter;
use crate::vault::write::WriteDeny;
use crate::{
    clock, eval,
    read::{since, tree},
    serve::{browse, render, ui},
    store::catalog,
    text::operators,
    vault::{capture, daily, edit, task},
};

pub(super) async fn ui_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Html<String>, ApiError> {
    let creds = ui_creds(&headers)?;
    let html = spawn_blocking(move || {
        let access = ui_access(&state, &creds)?;
        let report = health_report(&state).map_err(classify)?;
        let side = ui_side(&state, &access, "")?;
        Ok(ui::status(&report, &side))
    })
    .await
    .map_err(|err| {
        eprintln!("ui status: {err}");
        ApiError::internal()
    })??;
    Ok(html)
}

#[derive(Deserialize)]
pub(super) struct UiSearch {
    q: Option<String>,
    #[serde(flatten)]
    filters: UiFilters,
}

#[derive(Deserialize)]
pub(super) struct UiTree {
    open: Option<String>,
}

pub(super) async fn ui_home(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<UiSearch>,
) -> Result<Html<String>, ApiError> {
    let creds = ui_creds(&headers)?;
    let query = params.q.unwrap_or_default();
    let picked = params.filters.normalized();
    let html = spawn_blocking(move || {
        let access = ui_access(&state, &creds)?;
        let facets = browse::facets(&state.config, &access).map_err(classify)?;
        let side = ui_side(&state, &access, "")?;
        if query.trim().is_empty() {
            return Ok(ui::home(
                "",
                &picked,
                &facets,
                None,
                Vectors::Searched,
                &side,
            ));
        }
        let filters = Filters {
            project: picked.project.clone(),
            source: picked.source.clone(),
            doc_type: picked.doc_type.clone(),
            scope: picked.scope.clone(),
            limit: 20,
            // The reranker takes more than the page's budget, and the page shows no evidence
            rerank: false,
            evidence: false,
            debug: Ask {
                rows: None,
                lists: None,
                caller: Asker::Http,
            },
            ..Filters::default()
        };
        let result = match search_with(&state.config, &state.writer, &query, &filters, &access) {
            Ok(result) => result,
            Err(err) if err.downcast_ref::<BadQuery>().is_some() => {
                return Ok(ui::home(
                    &query,
                    &picked,
                    &facets,
                    Some(&[]),
                    Vectors::Searched,
                    &side,
                ));
            }
            Err(err) => return Err(classify(err)),
        };
        Ok(ui::home(
            &query,
            &picked,
            &facets,
            Some(&result.hits),
            if result.vectors.is_some() {
                Vectors::Skipped
            } else {
                Vectors::Searched
            },
            &side,
        ))
    })
    .await
    .map_err(|err| {
        eprintln!("ui search: {err}");
        ApiError::internal()
    })??;
    Ok(html)
}

/// Runs one UI page off the async runtime with the caller's access
async fn ui_page(
    state: AppState,
    headers: &HeaderMap,
    op: &'static str,
    job: impl FnOnce(&AppState, &Access) -> Result<Html<String>, ApiError> + Send + 'static,
) -> Result<Html<String>, ApiError> {
    let creds = ui_creds(headers)?;
    spawn_blocking(move || {
        let access = ui_access(&state, &creds)?;
        job(&state, &access)
    })
    .await
    .map_err(|err| {
        eprintln!("{op}: {err}");
        ApiError::internal()
    })?
}

pub(super) async fn ui_projects(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Html<String>, ApiError> {
    ui_page(state, &headers, "ui projects", |state, access| {
        let facets = browse::facets(&state.config, access).map_err(classify)?;
        let side = ui_side(state, access, "")?;
        Ok(ui::projects(&facets, &side))
    })
    .await
}

pub(super) async fn ui_project(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
) -> Result<Html<String>, ApiError> {
    ui_page(state, &headers, "ui project", move |state, access| {
        let project = browse::project(&state.config, &name, access).map_err(classify)?;
        let links =
            crate::serve::render::DocLinks::new(&state.config, access, "").map_err(classify)?;
        let side = ui_side(state, access, "")?;
        Ok(ui::project_page(&project, &links, &side))
    })
    .await
}

pub(super) async fn ui_tags(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Html<String>, ApiError> {
    ui_page(state, &headers, "ui tags", |state, access| {
        let tags = browse::tags(&state.config, access).map_err(classify)?;
        let side = ui_side(state, access, "")?;
        Ok(ui::tags(&tags, &side))
    })
    .await
}

pub(super) async fn ui_tag(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(tag): AxumPath<String>,
) -> Result<Html<String>, ApiError> {
    ui_page(state, &headers, "ui tag", move |state, access| {
        let tagged = browse::tagged(&state.config, access, &tag).map_err(classify)?;
        let types = catalog::types(&state.config, access).map_err(classify)?;
        let links =
            crate::serve::render::DocLinks::new(&state.config, access, "").map_err(classify)?;
        let side = ui_side(state, access, "")?;
        Ok(ui::tag(&tagged, &types, &links, &side))
    })
    .await
}

pub(super) async fn ui_recent(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(filters): Query<UiFilters>,
) -> Result<Html<String>, ApiError> {
    let filters = filters.normalized();
    ui_page(state, &headers, "ui recent", move |state, access| {
        let facets = browse::facets(&state.config, access).map_err(classify)?;
        let changes = since::recent(
            &state.config,
            filters.project.as_deref(),
            filters.source.as_deref(),
            SINCE_LIMIT,
            access,
        )
        .map_err(classify)?;
        let side = ui_side(state, access, "")?;
        Ok(ui::recent(&changes, &filters, &facets, &side))
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct UiReviews {
    project: Option<String>,
    #[serde(default)]
    skip: usize,
}

pub(super) async fn ui_reviews(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<UiReviews>,
) -> Result<Html<String>, ApiError> {
    ui_page(state, &headers, "ui reviews", move |state, access| {
        let project = params.project.as_deref().filter(|name| !name.is_empty());
        let facets = browse::facets(&state.config, access).map_err(classify)?;
        let found =
            browse::reviews(&state.config, access, project, params.skip).map_err(classify)?;
        let links = render::DocLinks::new(&state.config, access, "").map_err(classify)?;
        let side = ui_side(state, access, "")?;
        Ok(ui::reviews(
            &found,
            project,
            params.skip,
            &facets,
            &links,
            &side,
        ))
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct UiTasks {
    project: Option<String>,
    tag: Option<String>,
    path: Option<String>,
    done: Option<String>,
    stale: Option<String>,
}

pub(super) async fn ui_tasks(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<UiTasks>,
) -> Result<Html<String>, ApiError> {
    let filter = Filter {
        project: params.project,
        tag: params.tag,
        path: params.path,
        done: params
            .done
            .is_some_and(|done| done == "true" || done == "1"),
    }
    .normalized();
    let lines = if params.stale.is_some() {
        Lines::Changed
    } else {
        Lines::AsLoaded
    };
    ui_page(state, &headers, "ui tasks", move |state, access| {
        let facets = browse::facets(&state.config, access).map_err(classify)?;
        let items = task::list(&state.config, access, &filter).map_err(classify)?;
        let today = clock::today_date();
        let groups = task::group(items, &today);
        let side = ui_side(state, access, "")?;
        Ok(ui::tasks(&groups, &filter, &facets, &today, lines, &side))
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct TaskReq {
    path: String,
    line: i64,
    hash: String,
}

pub(super) async fn ui_task(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<TaskReq>,
) -> Response {
    ui_write(state, &headers, "ui task", move |state, access| {
        task::toggle(
            &state.config,
            &state.writer,
            access,
            &req.path,
            req.line,
            &req.hash,
        )
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct UiInbox {
    uploaded: Option<String>,
}

pub(super) async fn ui_inbox(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<UiInbox>,
) -> Result<Html<String>, ApiError> {
    // A stored name never holds a slash, so the upload script joins several names with one
    let uploaded: Vec<String> = params
        .uploaded
        .unwrap_or_default()
        .split('/')
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();
    ui_page(state, &headers, "ui inbox", move |state, access| {
        inbox_access(access)?;
        let inbox = browse::inbox(&state.config, access).map_err(classify)?;
        let side = ui_side(state, access, "")?;
        Ok(ui::inbox(&inbox, &uploaded, &side))
    })
    .await
}

pub(super) async fn ui_doc(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiError> {
    let creds = ui_creds(&headers)?;
    let html = spawn_blocking(move || {
        let access = ui_access(&state, &creds)?;
        let note = match get_with(&state.config, &state.writer, &id, &access) {
            Ok(note) => note,
            Err(err) if err.downcast_ref::<DocMissing>().is_some() => {
                let side = ui_side(&state, &access, "")?;
                return Ok((StatusCode::NOT_FOUND, ui::missing_note(&side)).into_response());
            }
            Err(err) => return Err(classify(err)),
        };
        let similar = similar_with(&state.config, &note, &access).map_err(classify)?;
        let links = crate::serve::render::DocLinks::new(&state.config, &access, &note.path)
            .map_err(classify)?;
        let session = note.doc_type == "session";
        let view = NoteView {
            similar,
            backlinks: if session {
                Vec::new()
            } else {
                browse::backlinks(&state.config, &note)
            },
            mentions: if session {
                Vec::new()
            } else {
                browse::mentions(&state.config, &access, &note).map_err(classify)?
            },
            edit: edit::writable(&state.config, &access, &note.path),
            daily: daily::nav(&state.config, &access, &note.path).map_err(classify)?,
        };
        let open = note.path.rsplit_once('/').map_or("", |(dir, _)| dir);
        let mut side = ui_side(&state, &access, open)?;
        side.current = Some(note.id.clone());
        Ok(ui::note(&note, &view, &links, &side).into_response())
    })
    .await
    .map_err(|err| {
        eprintln!("ui get: {err}");
        ApiError::internal()
    })??;
    Ok(html)
}

/// Serves an image from inside a source. The viewer needs a grant that reads the file's path
pub(super) async fn ui_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(path): AxumPath<String>,
) -> Result<Response, ApiError> {
    let creds = ui_creds(&headers)?;
    spawn_blocking(move || {
        let access = ui_access(&state, &creds)?;
        let (name, rel) = path.split_once('/').ok_or_else(ApiError::not_found)?;
        let file = render::readable_file(&state.config, &access, name, rel)
            .ok_or_else(ApiError::not_found)?;
        let kind = render::image_type(&file).ok_or_else(ApiError::not_found)?;
        let bytes = fs::read(&file).map_err(|_| ApiError::not_found())?;
        Ok((
            [
                (CONTENT_TYPE, kind),
                (X_CONTENT_TYPE_OPTIONS, "nosniff"),
                // An SVG may hold a script, and this keeps it from running
                (
                    CONTENT_SECURITY_POLICY,
                    "default-src 'none'; style-src 'unsafe-inline'; sandbox",
                ),
            ],
            bytes,
        )
            .into_response())
    })
    .await
    .map_err(|err| {
        eprintln!("ui file: {err}");
        ApiError::internal()
    })?
}

pub(super) async fn ui_tree(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<UiTree>,
) -> Result<Html<String>, ApiError> {
    let creds = ui_creds(&headers)?;
    let open = params.open.unwrap_or_default();
    let html = spawn_blocking(move || {
        let access = ui_access(&state, &creds)?;
        if !access.has_read() {
            return Err(ApiError::forbidden());
        }
        Ok(ui::tree(&ui_side(&state, &access, &open)?))
    })
    .await
    .map_err(|err| {
        eprintln!("ui tree: {err}");
        ApiError::internal()
    })??;
    Ok(html)
}

/// Opens today's journal note. A GET writes nothing, so with no note yet it offers to create one
pub(super) async fn ui_today(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let creds = ui_creds(&headers)?;
    spawn_blocking(move || {
        let access = ui_access(&state, &creds)?;
        if !access.has_read() {
            return Err(ApiError::forbidden());
        }
        let config = &state.config;
        let date = daily::today();
        let day = daily::find(config, &access, &date).map_err(classify)?;
        if let Some(day) = day {
            let url = format!("/ui/docs/{}", day.id);
            return Ok(Redirect::to(&url).into_response());
        }

        if edit::writable_source(config, &access, daily::source(config)) {
            let side = ui_side(&state, &access, daily::folder(config))?;
            return Ok(ui::today_missing(&date, &side).into_response());
        }

        let url = format!("/ui/tree?open={}", render::encode(daily::folder(config)));
        Ok(Redirect::to(&url).into_response())
    })
    .await
    .map_err(|err| {
        eprintln!("ui today: {err}");
        ApiError::internal()
    })?
}

#[derive(Serialize)]
pub(super) struct TodayUrl {
    url: String,
}

/// Creates today's journal note when it is missing and the viewer may, and returns where to go
pub(super) async fn ui_today_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(_): Json<serde_json::Value>,
) -> Response {
    ui_write(state, &headers, "ui today", move |state, access| {
        let config = &state.config;
        let date = daily::today();
        if let Some(day) = daily::find(config, access, &date)? {
            return Ok(TodayUrl {
                url: format!("/ui/docs/{}", day.id),
            });
        }

        if !edit::writable_source(config, access, daily::source(config)) {
            return Ok(TodayUrl {
                url: format!("/ui/tree?open={}", render::encode(daily::folder(config))),
            });
        }

        let path = daily::ensure(config, &state.writer, access, &date)?;
        Ok(TodayUrl {
            url: format!("/ui/edit/{}", render::path_enc(&path)),
        })
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct UiNew {
    dir: Option<String>,
    name: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct SaveReq {
    path: String,
    text: String,
    hash: String,
}

#[derive(Deserialize)]
pub(super) struct CreateReq {
    dir: String,
    name: String,
    #[serde(default)]
    template: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct RenameReq {
    from: String,
    to: String,
    #[serde(default)]
    hash: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct DeleteReq {
    path: String,
    #[serde(default)]
    hash: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct PreviewReq {
    path: String,
    text: String,
}

#[derive(Deserialize)]
pub(super) struct CompleteParams {
    #[serde(default)]
    q: String,
    #[serde(default)]
    from: Option<String>,
}

/// A stale save returns the file as it is now, so the editor can show both versions
fn edit_error(err: anyhow::Error) -> Response {
    if let Some(stale) = err.downcast_ref::<Stale>() {
        let body =
            serde_json::json!({ "error": "conflict", "text": stale.text, "hash": stale.hash });
        return (StatusCode::CONFLICT, Json(body)).into_response();
    }

    if err.downcast_ref::<Exists>().is_some() {
        return ApiError(StatusCode::CONFLICT, "exists".into()).into_response();
    }

    classify(err).into_response()
}

/// Runs one UI write off the async runtime. The JSON body makes a cross-site post fail its CORS preflight
async fn ui_write<T: Serialize + Send + 'static>(
    state: AppState,
    headers: &HeaderMap,
    op: &'static str,
    job: impl FnOnce(&AppState, &Access) -> Result<T> + Send + 'static,
) -> Response {
    let creds = match ui_creds(headers) {
        Ok(creds) => creds,
        Err(err) => return err.into_response(),
    };
    let out = spawn_blocking(move || {
        let access = match ui_access(&state, &creds) {
            Ok(access) => access,
            Err(err) => return err.into_response(),
        };
        match job(&state, &access) {
            Ok(value) => Json(value).into_response(),
            Err(err) => edit_error(err),
        }
    })
    .await;
    out.unwrap_or_else(|err| {
        eprintln!("{op}: {err}");
        ApiError::internal().into_response()
    })
}

pub(super) async fn ui_edit(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(path): AxumPath<String>,
) -> Result<Response, ApiError> {
    let creds = ui_creds(&headers)?;
    spawn_blocking(move || {
        let access = ui_access(&state, &creds)?;
        let open = path.rsplit_once('/').map_or("", |(dir, _)| dir);
        let side = ui_side(&state, &access, open)?;
        match edit::load(&state.config, &access, &path) {
            Ok(loaded) => Ok(ui::editor(&loaded, &side).into_response()),
            Err(err) if err.downcast_ref::<DocMissing>().is_some() => {
                Ok((StatusCode::NOT_FOUND, ui::missing_note(&side)).into_response())
            }
            Err(err) => Err(classify(err)),
        }
    })
    .await
    .map_err(|err| {
        eprintln!("ui edit: {err}");
        ApiError::internal()
    })?
}

pub(super) async fn ui_new(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<UiNew>,
) -> Result<Html<String>, ApiError> {
    let dir = params.dir.unwrap_or_default();
    let name = params.name.unwrap_or_default();
    ui_page(state, &headers, "ui new", move |state, access| {
        let source = dir.split('/').next().unwrap_or_default();
        if !edit::writable_source(&state.config, access, source) {
            return Err(ApiError::forbidden());
        }

        let side = ui_side(state, access, &dir)?;
        let templates = edit::templates(&state.config, access).map_err(classify)?;
        Ok(ui::new_note(&dir, &name, &templates, &side))
    })
    .await
}

pub(super) async fn ui_capture_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(form): Query<CaptureForm>,
) -> Result<Html<String>, ApiError> {
    ui_page(state, &headers, "ui capture", move |state, access| {
        if !access.is_owner() {
            return Err(ApiError::forbidden());
        }

        let side = ui_side(state, access, "")?;
        Ok(ui::capture(&form, &side))
    })
    .await
}

pub(super) async fn ui_capture(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<Capture>,
) -> Response {
    ui_write(state, &headers, "ui capture", move |state, access| {
        capture::capture(&state.config, &state.writer, access, &req, None)
    })
    .await
}

pub(super) async fn ui_save(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<SaveReq>,
) -> Response {
    ui_write(state, &headers, "ui save", move |state, access| {
        edit::save(
            &state.config,
            &state.writer,
            access,
            &req.path,
            &req.text,
            &req.hash,
        )
    })
    .await
}

pub(super) async fn ui_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateReq>,
) -> Response {
    ui_write(state, &headers, "ui create", move |state, access| {
        let new = crate::vault::edit::New {
            template: req.template.as_deref().filter(|path| !path.is_empty()),
            ..Default::default()
        };
        let make = |name: &str| {
            let path = edit::note_path(&req.dir, name)?;
            edit::create(&state.config, &state.writer, access, &path, &new, None)
        };
        if !req.name.trim().is_empty() {
            return make(&req.name);
        }

        let name = edit::unnamed();
        let mut made = make(&name);
        for n in 2..=20 {
            if !made.as_ref().is_err_and(Error::is::<Exists>) {
                break;
            }
            made = make(&format!("{name}-{n}"));
        }
        made
    })
    .await
}

pub(super) async fn ui_rename(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<RenameReq>,
) -> Response {
    ui_write(state, &headers, "ui rename", move |state, access| {
        let to = match req.to.trim().rsplit_once('/') {
            Some((dir, name)) => edit::note_path(dir, name)?,
            None => return Err(BadQuery("the new path has no source".into()).into()),
        };
        edit::rename(
            &state.config,
            &state.writer,
            access,
            &req.from,
            &to,
            req.hash.as_deref(),
        )
    })
    .await
}

pub(super) async fn ui_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<DeleteReq>,
) -> Response {
    ui_write(state, &headers, "ui delete", move |state, access| {
        edit::delete(
            &state.config,
            &state.writer,
            access,
            &req.path,
            req.hash.as_deref(),
        )
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct BlockReq {
    path: String,
    block: usize,
    hash: String,
}

/// Gives a block of a note a `^id`, so the reading view can copy a link to it
pub(super) async fn ui_block(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<BlockReq>,
) -> Response {
    ui_write(state, &headers, "ui block", move |state, access| {
        edit::block_id(
            &state.config,
            &state.writer,
            access,
            &req.path,
            req.block,
            &req.hash,
        )
    })
    .await
}

pub(super) async fn ui_preview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<PreviewReq>,
) -> Response {
    ui_write(state, &headers, "ui preview", move |state, access| {
        if !edit::writable(&state.config, access, &req.path) {
            return Err(WriteDeny("only the owner previews from the editor").into());
        }

        let links = crate::serve::render::DocLinks::new(&state.config, access, &req.path)?;
        let html = render::note(&req.text, &links);
        Ok(serde_json::json!({ "html": html }))
    })
    .await
}

/// Notes for the editor's `[[` picker. A note in the same source links by its path in the source
/// The rows under the search box and in the editor's `[[` picker, as HTML from the same template
/// as the results page
pub(super) async fn ui_complete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<CompleteParams>,
) -> Result<Html<String>, ApiError> {
    ui_page(state, &headers, "ui complete", move |state, access| {
        let rows = browse::complete(&state.config, access, &params.q).map_err(classify)?;
        let query = params.q.trim();
        let narrowed = operators::parse(query).narrows();
        let create = match (
            &params.from,
            rows.is_empty() && !query.is_empty() && !narrowed,
        ) {
            (None, true) => writable_sources(state, access).first().map(|dir| {
                format!(
                    "/ui/new?dir={}&name={}",
                    render::encode(dir),
                    render::encode(query)
                )
            }),
            _ => None,
        };
        Ok(ui::complete(
            &rows,
            query,
            create.as_deref(),
            params.from.as_deref(),
        ))
    })
    .await
}

pub(super) async fn ui_css() -> Response {
    asset("text/css; charset=utf-8", ui::css())
}

pub(super) async fn ui_js() -> Response {
    asset("text/javascript; charset=utf-8", ui::js())
}

/// The file name holds a hash of the font, so only the current name is served
pub(super) async fn ui_font(AxumPath(name): AxumPath<String>) -> Response {
    match ui::font(&name) {
        Some(bytes) => (
            [
                (CONTENT_TYPE, "font/woff2"),
                (CACHE_CONTROL, "public, max-age=31536000, immutable"),
            ],
            bytes,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Every browser that runs wasm accepts gzip, so the module is stored and sent compressed
pub(super) async fn ui_calc_wasm() -> Response {
    (
        [
            (CONTENT_TYPE, "application/wasm"),
            (CONTENT_ENCODING, "gzip"),
            (CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        ui::calc_wasm(),
    )
        .into_response()
}

/// The assets hold no data, and each page asks for them with a version that changes with them
fn asset(kind: &'static str, body: &'static str) -> Response {
    (
        [
            (CONTENT_TYPE, kind),
            (CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        body,
    )
        .into_response()
}

/// The left column: the tree open at `open`, the projects and the sources the viewer may write
fn ui_side(state: &AppState, access: &Access, open: &str) -> Result<Side, ApiError> {
    if !access.has_read() {
        return Ok(Side::default());
    }

    Ok(Side {
        tree: tree::build(&state.config, access, open).map_err(classify)?,
        projects: browse::facets(&state.config, access)
            .map_err(classify)?
            .projects,
        writable: writable_sources(state, access),
        current: None,
    })
}

fn writable_sources(state: &AppState, access: &Access) -> Vec<String> {
    state
        .config
        .sources
        .iter()
        .filter(|source| edit::writable_source(&state.config, access, &source.name))
        .map(|source| source.name.clone())
        .collect()
}

pub(super) async fn ui_eval(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Html<String>, ApiError> {
    let creds = ui_creds(&headers)?;
    let html = spawn_blocking(move || {
        let access = ui_access(&state, &creds)?;
        // brain eval searches with Access::all(), so hits can list personal and finance paths
        if !access.has_admin() {
            return Err(ApiError::forbidden());
        }
        let outcome = eval::last(&state.config).map_err(|err| {
            eprintln!("ui eval: {err:#}");
            ApiError::internal()
        })?;
        let history = eval::history::read(&state.config.data_dir).map_err(|err| {
            eprintln!("ui eval: {err:#}");
            ApiError::internal()
        })?;
        let side = ui_side(&state, &access, "")?;
        Ok(ui::eval(outcome.as_ref(), &history, &side))
    })
    .await
    .map_err(|err| {
        eprintln!("ui eval: {err}");
        ApiError::internal()
    })??;
    Ok(html)
}

pub(super) async fn ui_upload(
    State(state): State<AppState>,
    req: Request,
) -> Result<Json<Stored>, ApiError> {
    let creds = ui_creds(req.headers())?;
    store_inbox(state, creds, req).await
}
