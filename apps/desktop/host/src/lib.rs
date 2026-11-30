//! Phase 1 of the runtime host: HTTP/SPA skeleton only.
//!
//! The contract lives in `docs/contracts/host-ui-v1.md` of the docs repository.
//! This crate deliberately owns no chat session yet; the old Tauri commands stay
//! untouched until the host can take them over.

use std::{
    collections::HashMap,
    convert::Infallible,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

mod artifacts;
pub mod awake;
pub mod control;
mod environment;
pub mod events;
mod files;
pub mod installation;
pub mod known_models;
pub mod provider_answers;
mod provider_error;
pub mod run_marks;
pub mod runtime;
pub mod session;
pub mod sessions_repair;
pub mod waiting_messages;
pub mod web_access;

use session::{ApiError, CreateRequest, SendRequest, SessionManager};

use axum::{
    body::Body,
    extract::{Path as AxumPath, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode, Uri},
    middleware::Next,
    response::{
        sse::{Event as SseEvent, KeepAlive, Sse},
        IntoResponse, Redirect, Response,
    },
    routing::get,
    Json, Router,
};
use chrono::{DateTime, SecondsFormat, Utc};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::{io::AsyncReadExt, sync::broadcast};

pub const COOKIE_NAME: &str = "jouzu_host";
/// 2: `host.json` no longer carries the API token (#130).
pub const HOST_SCHEMA: u32 = 2;
/// Stamped by `scripts/build-app.mjs`; the shell checks it matches its own.
pub const BUILD_ID: &str = env!("JOUZU_BUILD_ID");
pub const COMMIT: &str = env!("JOUZU_COMMIT");

#[derive(Clone)]
pub struct AppState {
    pub token: Arc<String>,
    pub port: u16,
    pub dist: PathBuf,
    pub started: Instant,
    pub version: String,
    pub sessions: Arc<SessionManager>,
    pub control: Arc<control::ControlManager>,
    pub events: Arc<events::EventHub>,
    pub web: Arc<web_access::WebAccess>,
}

#[derive(Debug, Serialize)]
pub struct HostInfo {
    pub schema: u32,
    #[serde(rename = "hostVersion")]
    pub host_version: String,
    pub build: String,
    pub pid: u32,
    pub port: u16,
    #[serde(rename = "startedAt")]
    pub started_at: String,
}

/// The directory the host writes `host.json` and logs into.
pub fn host_home() -> Result<PathBuf, String> {
    if let Some(value) = std::env::var_os("JOUZU_HOST_HOME") {
        if !value.is_empty() {
            return Ok(PathBuf::from(value));
        }
    }
    let local = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is unavailable")?;
    Ok(PathBuf::from(local).join("Shisa.ai").join("JouzuDesktop"))
}

pub fn host_lock_path(home: &Path) -> PathBuf {
    home.join("host.lock")
}

/// An exclusively held marker for the process lifetime. On Windows the handle is
/// opened without read/write sharing, so a second host cannot open it at all;
/// FILE_SHARE_DELETE lets this process remove the file on clean exit. On macOS and
/// Linux the file is opened normally and held with an exclusive advisory lock
/// (`flock`), which every host takes the same way and the kernel drops when the
/// process ends, so a crashed host never leaves a live lock behind.
#[derive(Debug)]
pub struct HostLock {
    path: PathBuf,
    file: Option<std::fs::File>,
}

impl HostLock {
    /// Takes the lock, or refuses at once while another host holds it.
    pub fn acquire(home: &Path) -> Result<Self, String> {
        Self::take(home, false)
    }

    /// Takes the lock once the previous holder lets go. For a host owned by a window
    /// (`--exit-with-stdin`): the app runs one window at a time, so a holder can only be
    /// the host of a window that has already ended, which stops on its own when its pipe
    /// closes. Reopening the app right after a Force Quit waits for that instead of failing.
    /// On Windows the previous window's job object ends its host, and this is `acquire`.
    pub fn acquire_after_previous(home: &Path) -> Result<Self, String> {
        Self::take(home, true)
    }

    fn take(home: &Path, wait: bool) -> Result<Self, String> {
        #[cfg(windows)]
        let _ = wait;
        std::fs::create_dir_all(home)
            .map_err(|error| format!("Cannot create host home: {error}"))?;
        let path = host_lock_path(home);
        loop {
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).create(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                // FILE_SHARE_DELETE only: no other process may read or write it.
                options.share_mode(0x00000004);
            }
            let file = match options.open(&path) {
                Ok(file) => file,
                Err(error) if is_locked(&error) => return Err(live_host_message(home)),
                Err(error) => return Err(format!("Cannot lock {}: {error}", path.display())),
            };
            #[cfg(not(windows))]
            {
                match file.try_lock() {
                    Ok(()) => {}
                    Err(std::fs::TryLockError::WouldBlock) if wait => {
                        // Said once, so a window that gives up waiting can tell why.
                        eprintln!(
                            "Waiting for the previous jouzu-host to stop. {}",
                            live_host_message(home)
                        );
                        file.lock()
                            .map_err(|error| format!("Cannot lock {}: {error}", path.display()))?;
                    }
                    Err(std::fs::TryLockError::WouldBlock) => return Err(live_host_message(home)),
                    Err(std::fs::TryLockError::Error(error)) => {
                        return Err(format!("Cannot lock {}: {error}", path.display()))
                    }
                }
                // A host that exits removes the file while it still holds the lock. If
                // that happened between our open and our lock, we hold a file that is no
                // longer at the path, and the next host would lock a new one: start over.
                if !same_file(&file, &path) {
                    continue;
                }
            }
            return Ok(Self {
                path,
                file: Some(file),
            });
        }
    }
}

#[cfg(not(windows))]
fn same_file(file: &std::fs::File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), std::fs::metadata(path)) {
        (Ok(held), Ok(named)) => held.dev() == named.dev() && held.ino() == named.ino(),
        _ => false,
    }
}

impl Drop for HostLock {
    fn drop(&mut self) {
        // Removed while still held: on Windows the handle allows FILE_SHARE_DELETE; on
        // Unix a host that opened the old file finds it gone after locking and retries.
        let _ = std::fs::remove_file(&self.path);
        self.file.take();
    }
}

fn is_locked(error: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        matches!(error.raw_os_error(), Some(32) | Some(33))
    }
    #[cfg(not(windows))]
    {
        // On Unix opening never fails because of another host; the lock does.
        let _ = error;
        false
    }
}

fn live_host_message(home: &Path) -> String {
    let info = std::fs::read(host_file_path(home))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    match info {
        Some(value) => format!(
            "Another jouzu-host is already running (pid {}, port {}). Stop it before starting a new one.",
            value.get("pid").and_then(Value::as_u64).unwrap_or(0),
            value.get("port").and_then(Value::as_u64).unwrap_or(0)
        ),
        None => "Another jouzu-host is already starting. Stop it before starting a new one.".to_string(),
    }
}
pub fn host_file_path(home: &Path) -> PathBuf {
    home.join("host.json")
}

/// Writes what a client needs to find this host. Never the API token: the
/// agent's tools run as the same user and can read every file here (#130).
/// The token goes only to the process that started the host (`ready_line`).
pub fn write_host_file(home: &Path, port: u16, version: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(home).map_err(|error| format!("Cannot create host home: {error}"))?;
    let info = HostInfo {
        schema: HOST_SCHEMA,
        host_version: version.to_string(),
        build: BUILD_ID.to_string(),
        pid: std::process::id(),
        port,
        started_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    };
    let path = host_file_path(home);
    let bytes = serde_json::to_vec_pretty(&info).map_err(|error| error.to_string())?;
    std::fs::write(&path, bytes).map_err(|error| format!("Cannot write host.json: {error}"))?;
    Ok(path)
}

/// Removes the discovery file only when it still names this process and port.
pub fn remove_host_file(home: &Path, port: u16) {
    let path = host_file_path(home);
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    if value.get("pid").and_then(Value::as_u64) != Some(std::process::id() as u64) {
        return;
    }
    if value.get("port").and_then(Value::as_u64) != Some(port as u64) {
        return;
    }
    let _ = std::fs::remove_file(path);
}

/// One JSON line per event. Callers never pass secrets (the token is not logged).
pub fn log(home: &Path, level: &str, event: &str, fields: Value) {
    let path = home.join("logs");
    if std::fs::create_dir_all(&path).is_err() {
        return;
    }
    let record = json!({
        "ts": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "level": level,
        "event": event,
        "fields": fields,
    });
    use std::io::Write;
    // One whole line per write, one writer at a time: lines from concurrent
    // sessions must never interleave (Windows appends are not atomic).
    static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let line = format!("{record}\n");
    let _guard = WRITER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path.join("host.log"))
    {
        let _ = file.write_all(line.as_bytes());
    }
}

/// The host's first and only stdout line, for the process that started it:
/// where it listens and the token that opens its API. It is the one place the
/// token leaves the process.
static STOPPING: std::sync::LazyLock<tokio::sync::watch::Sender<bool>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(false).0);

/// The host is stopping: every event stream ends now. Without this, a graceful
/// shutdown waits for clients to hang up, and an open window never does.
pub fn begin_shutdown() {
    STOPPING.send_replace(true);
}

async fn stopping() {
    let mut stopping = STOPPING.subscribe();
    let _ = stopping.wait_for(|stopping| *stopping).await;
}

pub fn ready_line(port: u16, token: &str) -> String {
    json!({ "event": "ready", "port": port, "token": token, "build": BUILD_ID }).to_string()
}

pub fn new_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/health", get(health))
        .route("/status", get(host_status))
        .route("/timing", axum::routing::post(record_ui_timing))
        .route("/runtime/warm", get(warm_runtime).post(aim_warm_runtime))
        .route("/runtime/{action}", axum::routing::post(runtime_operation))
        .route("/environment", get(read_environment))
        .route("/capabilities", get(capabilities))
        .route(
            "/web-access",
            get(web_access_snapshot).put(update_web_access),
        )
        .route(
            "/web-access/pairing",
            axum::routing::post(start_web_pairing).delete(cancel_web_pairing),
        )
        .route(
            "/web-access/devices",
            axum::routing::delete(revoke_all_web_devices),
        )
        .route(
            "/web-access/devices/{id}",
            axum::routing::delete(revoke_web_device),
        )
        .route("/app", get(app_view))
        .route("/config/{kind}", axum::routing::post(config_enqueue))
        .route(
            "/config/operations/{id}/cancel",
            axum::routing::post(config_cancel),
        )
        .route("/events", get(global_events))
        .route("/models", get(models))
        .route("/tools", get(tools_snapshot).patch(update_tools))
        .route("/tools/refresh", axum::routing::post(refresh_tools))
        .route(
            "/attribution",
            get(attribution_snapshot).put(update_attribution),
        )
        .route("/mcp", get(mcp_snapshot))
        .route("/workspaces", get(list_workspaces).post(add_workspaces))
        .route("/workspaces/forget", axum::routing::post(forget_workspace))
        .route("/sessions", get(list_sessions).post(create_session))
        .route("/sessions/persisted", get(persisted_sessions))
        .route("/sessions/flow", get(session_flow))
        .route("/sessions/timing", get(session_timing))
        .route("/sessions/history", get(history_preview))
        .route("/sessions/branch", axum::routing::post(branch_session))
        .route("/sessions/recover", axum::routing::post(recover_session))
        .route("/sessions/update", axum::routing::post(update_session))
        .route("/sessions/seen", axum::routing::post(session_seen))
        .route("/artifacts", get(list_artifacts))
        .route("/artifacts/counts", get(artifact_counts))
        .route(
            "/artifacts/{id}",
            get(read_artifact).delete(delete_artifact),
        )
        .route("/files", get(list_files))
        .route("/files/snapshot", get(snapshot_files))
        .route("/files/read", get(read_file))
        .route(
            "/sessions/sanitize-images",
            axum::routing::post(sanitize_session_images),
        )
        .route("/sessions/stop-all", axum::routing::post(stop_all_sessions))
        .route("/sessions/{id}", get(get_session))
        .route("/sessions/{id}/messages", get(history).post(send_message))
        .route(
            "/sessions/{id}/model",
            axum::routing::post(select_session_model),
        )
        .route(
            "/sessions/{id}/thinking",
            axum::routing::post(select_session_thinking),
        )
        .route(
            "/sessions/{id}/interrupt",
            axum::routing::post(interrupt_session),
        )
        .route("/sessions/{id}/cancel", axum::routing::post(cancel_session))
        .route("/sessions/{id}/queue", axum::routing::post(queue_session))
        .route(
            "/sessions/{id}/attachments/{attachment}",
            get(session_attachment),
        )
        .route("/sessions/{id}/stop", axum::routing::post(stop_session))
        .route("/sessions/{id}/view", axum::routing::post(view_session))
        .route("/sessions/{id}/snapshot", get(session_snapshot))
        .route("/sessions/{id}/stats", get(session_stats))
        .route(
            "/sessions/{id}/compact",
            axum::routing::post(compact_session),
        )
        .route("/sessions/{id}/export", axum::routing::post(export_session))
        .route("/sessions/{id}/reload", axum::routing::post(reload_session))
        .route("/sessions/{id}/events", get(session_events))
        .route(
            "/approvals/{id}/decision",
            axum::routing::post(decide_approval),
        )
        .route(
            "/questions/{id}/answer",
            axum::routing::post(answer_question),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_auth,
        ))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            log_failures,
        ));

    Router::new()
        .route("/", get(root))
        .route("/pair", get(pair_device))
        .nest("/v1", api)
        .fallback(get(static_file))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            desktop_cors,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            host_origin_guard,
        ))
        .with_state(state)
}

#[derive(Deserialize)]
struct ArtifactQuery {
    kind: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
}

async fn list_artifacts(
    State(state): State<AppState>,
    Query(query): Query<ArtifactQuery>,
) -> Json<Value> {
    Json(artifacts::list(
        state.sessions.runtime_home(),
        query.kind.as_deref(),
        query.session_id.as_deref(),
    ))
}

async fn artifact_counts(State(state): State<AppState>) -> Json<Value> {
    Json(artifacts::counts(state.sessions.runtime_home()))
}

async fn read_artifact(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    artifacts::read(state.sessions.runtime_home(), &id)
        .map(Json)
        .map_err(|message| {
            ApiError::new(StatusCode::NOT_FOUND, "artifact-not-found", message, false)
        })
}

async fn delete_artifact(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    artifacts::delete(state.sessions.runtime_home(), &id)
        .map(|()| Json(json!({ "status": "deleted" })))
        .map_err(|message| {
            ApiError::new(StatusCode::NOT_FOUND, "artifact-not-found", message, false)
        })
}

#[derive(Deserialize)]
struct FilesQuery {
    path: String,
}

async fn snapshot_files(Query(query): Query<FilesQuery>) -> Result<Json<Value>, ApiError> {
    files::snapshot(&query.path)
        .map(Json)
        .map_err(|message| ApiError::bad_request(message))
}

async fn list_files(
    State(state): State<AppState>,
    Query(query): Query<FilesQuery>,
) -> Result<Json<Value>, ApiError> {
    if !state.sessions.workspace_allowed(&query.path) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "That folder is outside the allowed workspaces",
            false,
        ));
    }
    files::list(&query.path)
        .map(Json)
        .map_err(|message| ApiError::bad_request(message))
}

async fn read_file(Query(query): Query<FilesQuery>) -> Result<Json<Value>, ApiError> {
    files::read(&query.path)
        .map(Json)
        .map_err(|message| ApiError::bad_request(message))
}

#[derive(serde::Deserialize)]
struct SessionFilePath {
    sessionPath: String,
}

async fn sanitize_session_images(
    Json(body): Json<SessionFilePath>,
) -> Result<Json<Value>, ApiError> {
    sessions_repair::sanitize_images(&body.sessionPath)
        .map(Json)
        .map_err(|message| ApiError::bad_request(message))
}

async fn stop_all_sessions(State(state): State<AppState>) -> Json<Value> {
    state.sessions.stop_all();
    Json(json!({ "stopped": true }))
}

async fn list_workspaces(State(state): State<AppState>) -> Json<Value> {
    Json(json!({ "workspaces": state.sessions.workspaces() }))
}

#[derive(Deserialize)]
struct AddWorkspacesRequest {
    #[serde(default)]
    paths: Vec<String>,
}

async fn add_workspaces(
    State(state): State<AppState>,
    Json(request): Json<AddWorkspacesRequest>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!({
        "workspaces": state.sessions.add_workspaces(&request.paths)?,
    })))
}

#[derive(Deserialize)]
struct ForgetWorkspaceRequest {
    id: String,
}

async fn forget_workspace(
    State(state): State<AppState>,
    Json(request): Json<ForgetWorkspaceRequest>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!({
        "workspaces": state.sessions.forget_workspace(&request.id)?,
    })))
}

async fn list_sessions(State(state): State<AppState>) -> Json<Value> {
    Json(json!({ "sessions": state.sessions.list() }))
}

#[derive(Deserialize)]
struct PersistedQuery {
    #[serde(rename = "workspacePath")]
    workspace_path: Option<String>,
    #[serde(default)]
    refresh: Option<String>,
}

async fn persisted_sessions(
    State(state): State<AppState>,
    Query(query): Query<PersistedQuery>,
) -> Json<Value> {
    let refresh = query
        .refresh
        .as_deref()
        .is_some_and(|value| value == "1" || value == "true");
    Json(json!({
        "sessions": state
            .sessions
            .persisted(query.workspace_path.as_deref(), refresh),
    }))
}

#[derive(Deserialize)]
struct UpdateSessionRequest {
    #[serde(rename = "sessionPath")]
    session_path: String,
    pinned: Option<bool>,
    archived: Option<bool>,
    title: Option<String>,
}

async fn update_session(
    State(state): State<AppState>,
    Json(request): Json<UpdateSessionRequest>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(state.sessions.update_session(
        &request.session_path,
        request.pinned,
        request.archived,
        request.title,
    )?))
}

#[derive(Deserialize)]
struct SeenRequest {
    #[serde(rename = "sessionPath")]
    session_path: String,
}

/// A client shows this session now (#212): a run that ended unseen is seen.
async fn session_seen(
    State(state): State<AppState>,
    Json(request): Json<SeenRequest>,
) -> Json<Value> {
    Json(state.sessions.seen(&request.session_path))
}

#[derive(Deserialize)]
struct SessionPathQuery {
    #[serde(rename = "sessionPath")]
    session_path: String,
}

async fn session_flow(
    State(state): State<AppState>,
    Query(query): Query<SessionPathQuery>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!({
        "reports": state.sessions.flow_reports(&query.session_path)?,
    })))
}

async fn session_timing(
    State(state): State<AppState>,
    Query(query): Query<SessionPathQuery>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!({
        "timing": state.sessions.timing(&query.session_path)?,
    })))
}

#[derive(Deserialize)]
struct MessagesQuery {
    #[serde(rename = "sessionPath")]
    session_path: String,
    limit: Option<usize>,
    /// Read the messages before this position (the `nextBefore` of the later page).
    before: Option<usize>,
}

async fn history_preview(
    State(state): State<AppState>,
    Query(query): Query<MessagesQuery>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(state.sessions.messages(
        &query.session_path,
        query.limit,
        query.before,
    )?))
}

#[derive(Deserialize)]
struct BranchRequest {
    #[serde(rename = "sessionPath")]
    session_path: String,
    /// The user turn to branch through (1 = the first user message).
    turn: usize,
}

async fn branch_session(
    State(state): State<AppState>,
    Json(request): Json<BranchRequest>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!({
        "sessionPath": state
            .sessions
            .branch_session(&request.session_path, request.turn)?,
    })))
}

#[derive(Deserialize)]
struct RecoverRequest {
    #[serde(rename = "sessionPath")]
    session_path: String,
}

async fn recover_session(
    State(state): State<AppState>,
    Json(request): Json<RecoverRequest>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!({
        "sessionPath": state.sessions.recover_session(&request.session_path)?,
    })))
}

async fn create_session(
    State(state): State<AppState>,
    Json(request): Json<CreateRequest>,
) -> Result<Response, ApiError> {
    let client_id = request.client_id.clone();
    let new_conversation = request.session_path.is_none();
    let session = if new_conversation {
        state.sessions.create_pending(
            &request.workspace_path,
            request.session_path.clone(),
            request.key.clone(),
        )?
    } else {
        state
            .sessions
            .create(&request.workspace_path, request.session_path, request.key)?
    };
    if let Some(client_id) = client_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        state.sessions.hold(client_id, &session.id);
    }
    // A new conversation on the client's last pick: relayed to the runtime as
    // soon as its list offers it, before anything is sent.
    if let (true, Some(pick)) = (new_conversation, request.model.as_ref()) {
        if session.untouched_new() {
            session.request_model(&pick.provider, &pick.id);
        }
    }
    // The runtime starts now: the session's model is the one it reports.
    session.attach_early();
    // The session as it stands (model, queue, turn, prompts): the client starts
    // from this and follows events after `cursor`, so nothing published before
    // it subscribed (the model chosen at creation) is missed.
    let mut body = session.snapshot_event().data;
    body["workspacePath"] = json!(session.workspace_path);
    let mut response = (StatusCode::ACCEPTED, Json(body)).into_response();
    response.headers_mut().insert(
        header::LOCATION,
        HeaderValue::from_str(&format!("/v1/sessions/{}", session.id))
            .unwrap_or_else(|_| HeaderValue::from_static("/v1/sessions")),
    );
    Ok(response)
}

#[derive(Deserialize)]
struct ViewRequest {
    #[serde(rename = "clientId")]
    client_id: String,
}

/// The client now shows this session: its content streams to that client again.
async fn view_session(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<ViewRequest>,
) -> Result<Json<Value>, ApiError> {
    let session = state.sessions.get(&id).ok_or_else(session_not_found)?;
    state.sessions.hold(request.client_id.trim(), &session.id);
    Ok(Json(
        json!({ "sessionId": session.id, "cursor": session.cursor() }),
    ))
}

async fn get_session(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let session = state.sessions.get(&id).ok_or_else(session_not_found)?;
    Ok(Json(session.info()))
}

/// The session as it stands now, with the cursor it is current to. A client that
/// subscribed late compares the cursor with the events it already saw.
async fn session_snapshot(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let session = state.sessions.get(&id).ok_or_else(session_not_found)?;
    Ok(Json(session.snapshot_event().data))
}

async fn send_message(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<SendRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let session = state.sessions.get(&id).ok_or_else(session_not_found)?;
    if let Some(client_id) = request
        .client_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        state.sessions.hold(client_id, &session.id);
    }
    let value = session.send_with_client(
        &request.client_message_id,
        &request.text,
        request.client_id.as_deref(),
        &request.attachments,
    )?;
    Ok((StatusCode::ACCEPTED, Json(value)))
}

#[derive(Deserialize)]
struct SessionModelRequest {
    provider: String,
    model: String,
}

async fn select_session_model(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<SessionModelRequest>,
) -> Result<Json<Value>, ApiError> {
    let session = state.sessions.get(&id).ok_or_else(session_not_found)?;
    let model = session
        .select_model(&request.provider, &request.model)
        .await?;
    Ok(Json(json!({ "model": model })))
}

#[derive(Deserialize)]
struct SessionThinkingRequest {
    level: String,
}

async fn select_session_thinking(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<SessionThinkingRequest>,
) -> Result<Json<Value>, ApiError> {
    let session = state.sessions.get(&id).ok_or_else(session_not_found)?;
    // The runtime may clamp the level: the session reports the one it set.
    Ok(Json(session.select_thinking(&request.level).await?))
}

/// Usage counters for the status line. A session without a runtime yet has no
/// counters, which is an answer (`null`), not an error.
async fn session_stats(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let session = state.sessions.get(&id).ok_or_else(session_not_found)?;
    if !session.has_runtime() {
        return Ok(Json(json!({ "stats": null })));
    }
    let stats = session
        .request(
            json!({ "type": "get_session_stats" }),
            Duration::from_secs(10),
        )
        .await?;
    Ok(Json(json!({ "stats": stats })))
}

async fn compact_session(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let session = state.sessions.get(&id).ok_or_else(session_not_found)?;
    let data = session
        .request(json!({ "type": "compact" }), Duration::from_secs(300))
        .await?;
    Ok(Json(json!({ "data": data })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportRequest {
    output_path: String,
}

async fn export_session(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<ExportRequest>,
) -> Result<Json<Value>, ApiError> {
    if request.output_path.trim().is_empty() {
        return Err(ApiError::bad_request("outputPath is required"));
    }
    let session = state.sessions.get(&id).ok_or_else(session_not_found)?;
    let data = session
        .request(
            json!({ "type": "export_html", "outputPath": request.output_path }),
            Duration::from_secs(60),
        )
        .await?;
    Ok(Json(json!({ "data": data })))
}

/// Re-read the session's own saved file into its runtime. The host knows which
/// file that is, so the client does not name a path.
async fn reload_session(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let session = state.sessions.get(&id).ok_or_else(session_not_found)?;
    let path = session
        .saved_path()
        .ok_or_else(|| ApiError::bad_request("This session has no saved file yet"))?;
    let data = session
        .request(
            json!({ "type": "switch_session", "sessionPath": path }),
            Duration::from_secs(30),
        )
        .await?;
    Ok(Json(json!({ "data": data })))
}

async fn interrupt_session(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let session = state.sessions.get(&id).ok_or_else(session_not_found)?;
    Ok(Json(session.interrupt()?))
}

async fn cancel_session(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<CancelRequest>,
) -> Result<Json<Value>, ApiError> {
    let session = state.sessions.get(&id).ok_or_else(session_not_found)?;
    Ok(Json(session.cancel_message(&request.client_message_id)?))
}

async fn queue_session(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<QueueRequest>,
) -> Result<Json<Value>, ApiError> {
    let session = state.sessions.get(&id).ok_or_else(session_not_found)?;
    match request.action.as_str() {
        "continue" => Ok(Json(session.continue_queue()?)),
        "discard" => Ok(Json(session.discard_queue()?)),
        "retry" => Ok(Json(session.retry_failed()?)),
        _ => Err(ApiError::bad_request(
            "queue action must be continue, discard or retry",
        )),
    }
}

#[derive(Deserialize)]
struct QueueRequest {
    action: String,
}

#[derive(Deserialize)]
struct CancelRequest {
    #[serde(rename = "clientMessageId")]
    client_message_id: String,
}

async fn stop_session(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let session = state.sessions.get(&id).ok_or_else(session_not_found)?;
    session.stop();
    Ok(Json(json!({ "status": "stopped" })))
}

#[derive(Deserialize)]
struct EventsQuery {
    #[serde(rename = "clientId")]
    client_id: Option<String>,
    capabilities: Option<String>,
    after: Option<u64>,
}

#[derive(Deserialize)]
struct DecisionRequest {
    #[serde(rename = "clientId")]
    client_id: String,
    decision: String,
}

#[derive(Deserialize)]
struct AnswerRequest {
    #[serde(rename = "clientId")]
    client_id: String,
    answers: HashMap<String, String>,
}

async fn decide_approval(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<DecisionRequest>,
) -> Result<Json<Value>, ApiError> {
    if request.client_id.trim().is_empty() {
        return Err(ApiError::bad_request("clientId is required"));
    }
    if !state.sessions.client_can_prompt(&request.client_id) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "prompt-forbidden",
            "Client lacks the prompts capability",
            false,
        ));
    }
    let value = state
        .sessions
        .decide_approval(&id, &request.client_id, &request.decision)?;
    Ok(Json(value))
}

async fn answer_question(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<AnswerRequest>,
) -> Result<Json<Value>, ApiError> {
    if request.client_id.trim().is_empty() {
        return Err(ApiError::bad_request("clientId is required"));
    }
    if !state.sessions.client_can_prompt(&request.client_id) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "prompt-forbidden",
            "Client lacks the prompts capability",
            false,
        ));
    }
    let value = state
        .sessions
        .answer_question(&id, &request.client_id, &request.answers)?;
    Ok(Json(value))
}

struct SseClientGuard {
    session: Arc<session::Session>,
    attach: u64,
    client_id: String,
}

impl Drop for SseClientGuard {
    fn drop(&mut self) {
        self.session.leave_client(self.attach, &self.client_id);
    }
}

async fn session_events(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<EventsQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let client_id = query
        .client_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::bad_request("clientId is required"))?
        .to_string();
    let capabilities: Vec<String> = query
        .capabilities
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .collect();
    state.sessions.register_client(&client_id, &capabilities);
    let session = state.sessions.get(&id).ok_or_else(session_not_found)?;
    let attach = session.join_client(&client_id, &capabilities);
    let guard = SseClientGuard {
        session: session.clone(),
        attach,
        client_id: client_id.clone(),
    };
    let after = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .or(query.after)
        .unwrap_or(0);
    let mut receiver = session.subscribe();
    let (initial, mut last) = session.events_after(after);
    let stream = async_stream::stream! {
        let _guard = guard;
        for event in initial {
            last = event.id;
            yield Ok::<_, Infallible>(sse_event(event));
        }
        let stop = stopping();
        tokio::pin!(stop);
        loop {
            // A stopping host ends its streams instead of waiting for clients that
            // never hang up, so it exits as soon as it is asked to.
            let next = tokio::select! {
                _ = &mut stop => None,
                next = receiver.recv() => Some(next),
            };
            let Some(next) = next else { break };
            match next {
                Ok(event) if event.id > last => {
                    last = event.id;
                    yield Ok::<_, Infallible>(sse_event(event));
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let snapshot = session.snapshot_event();
                    last = snapshot.id;
                    yield Ok::<_, Infallible>(sse_event(snapshot));
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    };
    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response())
}

fn sse_event(event: session::SessionEvent) -> SseEvent {
    SseEvent::default()
        .id(event.id.to_string())
        .event(event.event)
        .data(serde_json::to_string(&event.data).unwrap_or_else(|_| "{}".to_string()))
}

/// The app-wide snapshot: configuration operations and the current settings.
async fn app_view(State(state): State<AppState>) -> Json<Value> {
    Json(state.control.view())
}

/// Queue one configuration operation. The body is checked against its kind;
/// the answer is the operation's id and position, never its outcome.
async fn config_enqueue(
    State(state): State<AppState>,
    AxumPath(kind): AxumPath<String>,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    // Read here, so a body that is not JSON gets the same typed refusal as a
    // wrong field, whatever its content type.
    let body: Value = if body.iter().all(u8::is_ascii_whitespace) {
        Value::Null
    } else {
        serde_json::from_slice(&body).map_err(|_| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "config-invalid",
                "The request body is not JSON",
                false,
            )
        })?
    };
    state
        .control
        .enqueue(&kind, &body)
        .map(|accepted| (StatusCode::ACCEPTED, Json(accepted)))
}

async fn config_cancel(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<StatusCode, ApiError> {
    if state.control.cancel(&id) {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "config-operation-unknown",
            "No such configuration operation is waiting or running",
            false,
        ))
    }
}

pub fn recycle_warm_runtime(sessions: &SessionManager) {
    // What runtimes said about models held for the old configuration; open
    // sessions' runtimes read the new one.
    sessions.forget_known_models();
    sessions.reload_configuration();
    if let Some(pool) = sessions.warm_runtime() {
        pool.recycle();
    }
}

/// One stream for every session and control event. The UI no longer opens a
/// connection per session; `Last-Event-ID` resumes from the hub ring.
async fn global_events(
    State(state): State<AppState>,
    Query(query): Query<EventsQuery>,
    headers: HeaderMap,
) -> Response {
    let after = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .or(query.after)
        .unwrap_or(0);
    // The global stream is the production path for every client: register the
    // client's capabilities here too, or prompt answers are refused (403).
    if let Some(client_id) = query
        .client_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let capabilities: Vec<String> = query
            .capabilities
            .as_deref()
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
            .collect();
        state.sessions.register_client(client_id, &capabilities);
    }
    // While this stream is open, the session the client has open is not reaped.
    let client_stream = query
        .client_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|client_id| state.sessions.connect_client(client_id));
    let viewer = query
        .client_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string);
    let latest = state.events.latest_seq();
    let summaries = state.sessions.summaries();
    // The app snapshot too: an update published before this stream opened is
    // not lost to a client that read `/v1/app` a moment earlier.
    let app_view = state.control.view();
    let sessions = state.sessions.clone();
    let mut receiver = state.events.subscribe();
    let events = state.events.clone();
    let stream = async_stream::stream! {
        let _client_stream = client_stream;
        let mut last = after;
        if after == 0 {
            // A fresh client gets current summaries, not the entire history ring.
            for mut summary in summaries {
                if let Some(object) = summary.as_object_mut() {
                    object.insert("seq".to_string(), json!(latest));
                }
                yield Ok::<_, Infallible>(sse_data("session.updated", latest, summary));
            }
            let mut app_view = app_view;
            if let Some(object) = app_view.as_object_mut() {
                object.insert("seq".to_string(), json!(latest));
            }
            yield Ok::<_, Infallible>(sse_data("app.updated", latest, app_view));
            last = latest;
        } else {
            let (replay, resync, latest) = events.replay_after(after);
            if resync {
                last = latest;
                yield Ok::<_, Infallible>(sse_data(
                    "resync",
                    latest,
                    json!({ "reason": "event-gap", "latestSeq": latest }),
                ));
                for mut summary in sessions.summaries() {
                    if let Some(object) = summary.as_object_mut() {
                        object.insert("seq".to_string(), json!(latest));
                    }
                    yield Ok::<_, Infallible>(sse_data("session.updated", latest, summary));
                }
            } else {
                for event in replay {
                    last = event.seq;
                    if withheld(&sessions, viewer.as_deref(), &event) { continue; }
                    yield Ok::<_, Infallible>(hub_sse_event(event));
                }
            }
        }
        let stop = stopping();
        tokio::pin!(stop);
        loop {
            let next = tokio::select! {
                _ = &mut stop => None,
                next = receiver.recv() => Some(next),
            };
            let Some(next) = next else { break };
            match next {
                Ok(event) if event.seq > last => {
                    last = event.seq;
                    if withheld(&sessions, viewer.as_deref(), &event) { continue; }
                    yield Ok::<_, Infallible>(hub_sse_event(event));
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let latest = events.latest_seq();
                    last = latest;
                    yield Ok::<_, Infallible>(sse_data(
                        "resync",
                        latest,
                        json!({ "reason": "slow-client", "latestSeq": latest }),
                    ));
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    };
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

/// What a session says, as opposed to what state it is in. Content goes only to a
/// client viewing that session; state (status, turns, the summary) goes to every
/// client, so a sidebar always knows which sessions are running. A client that
/// opens a session catches up from its history, which includes the partial reply.
const CONTENT_EVENTS: &[&str] = &[
    "message.start",
    "message.delta",
    "message.done",
    "message.custom",
    "tool.start",
    "tool.update",
    "tool.result",
    "runtime.event",
];

fn withheld(sessions: &SessionManager, viewer: Option<&str>, event: &events::HubEvent) -> bool {
    let Some(viewer) = viewer else { return false };
    if event.session_id.is_empty() || !CONTENT_EVENTS.contains(&event.event.as_str()) {
        return false;
    }
    sessions.viewing(viewer).as_deref() != Some(event.session_id.as_str())
}

fn hub_sse_event(event: events::HubEvent) -> SseEvent {
    sse_data(&event.event, event.seq, event.data)
}

fn sse_data(event: &str, seq: u64, data: Value) -> SseEvent {
    SseEvent::default()
        .id(seq.to_string())
        .event(event)
        .data(serde_json::to_string(&data).unwrap_or_else(|_| "{}".to_string()))
}

fn session_not_found() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "session-not-found",
        "No such session",
        false,
    )
}

async fn root(
    State(state): State<AppState>,
    listener: Option<axum::Extension<web_access::Listener>>,
    uri: Uri,
) -> Response {
    // The internal token is never exchanged on a web access listener.
    if matches!(
        listener.map(|value| value.0),
        Some(web_access::Listener::Web { .. })
    ) {
        return serve_index(&state).await;
    }
    let query = query_map(uri.query().unwrap_or(""));
    if let Some(token) = query.get("token").filter(|value| !value.is_empty()) {
        if token == state.token.as_str() {
            let cookie = format!("{COOKIE_NAME}={token}; HttpOnly; SameSite=Lax; Path=/");
            let target = if query.get("ui").map(String::as_str) == Some("host") {
                "/host"
            } else {
                "/"
            };
            let mut response = Redirect::to(target).into_response();
            match HeaderValue::from_str(&cookie) {
                Ok(value) => {
                    response.headers_mut().insert(header::SET_COOKIE, value);
                    response
                }
                Err(_) => unauthorized("Invalid token").into_response(),
            }
        } else {
            unauthorized("Invalid token").into_response()
        }
    } else {
        serve_index(&state).await
    }
}

/// Moments only the client can see: the loading page giving way, the user's own
/// message on screen, the first words painted, Stop shown. They land in host.log
/// beside the host's own `timing` lines, so one log times what the user saw.
#[derive(Deserialize)]
struct UiTiming {
    mark: String,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    #[serde(rename = "clientMessageId")]
    client_message_id: Option<String>,
}

const UI_TIMING_MARKS: &[&str] = &[
    "ui.boot",
    "loading.ready",
    "message.shown",
    "first_output.shown",
    "stop.shown",
];

async fn record_ui_timing(
    State(state): State<AppState>,
    Json(body): Json<UiTiming>,
) -> Result<Json<Value>, ApiError> {
    if !UI_TIMING_MARKS.contains(&body.mark.as_str()) {
        return Err(ApiError::bad_request("Unknown timing mark"));
    }
    log(
        state.sessions.home(),
        "info",
        "timing.ui",
        json!({
            "mark": body.mark,
            "session": body.session_id,
            "clientMessageId": body.client_message_id,
        }),
    );
    Ok(Json(json!({ "recorded": true })))
}

async fn health(State(state): State<AppState>) -> Response {
    Json(json!({
        "status": "ok",
        "hostVersion": state.version,
        "uptimeSeconds": state.started.elapsed().as_secs(),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct WarmQuery {
    #[serde(rename = "waitMs")]
    wait_ms: Option<u64>,
}

#[derive(Deserialize)]
struct AimWarmRequest {
    #[serde(rename = "workspacePath")]
    workspace_path: String,
}

/// Install, update or repair the runtime (ADR 0029). Answers at once; the
/// operation's progress and outcome are in `AppView.installation`. Asking while
/// one runs changes nothing.
async fn runtime_operation(
    State(state): State<AppState>,
    AxumPath(action): AxumPath<String>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let action = installation::Action::parse(&action)
        .ok_or_else(|| ApiError::bad_request("Unknown runtime operation"))?;
    let installation = state.sessions.installation().ok_or_else(|| {
        ApiError::new(
            StatusCode::CONFLICT,
            "runtime-not-managed",
            "This host runs a runtime it was given; it has no installation to change.",
            false,
        )
    })?;
    let started = installation.start(action);
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "started": started, "installation": installation.view() })),
    ))
}

/// The client opened a workspace: warm the runtime for it.
async fn aim_warm_runtime(
    State(state): State<AppState>,
    Json(request): Json<AimWarmRequest>,
) -> Result<Json<Value>, ApiError> {
    let Some(pool) = state.sessions.warm_runtime() else {
        return Ok(Json(json!({ "state": "off" })));
    };
    let workspace = std::fs::canonicalize(&request.workspace_path)
        .map_err(|_| ApiError::bad_request("workspacePath is unavailable"))?;
    if !workspace.is_dir() || !state.sessions.workspace_allowed(&request.workspace_path) {
        return Err(ApiError::bad_request(
            "workspacePath must be a known folder",
        ));
    }
    // In the spelling this folder's sessions already use.
    let text = state.sessions.folder_text(&workspace);
    // A client asking (loading, or its retry) is a fresh reason to try again.
    pool.reset_failures();
    pool.aim(std::path::Path::new(&text));
    // The window shows loading until this runtime is ready.
    pool.hurry();
    Ok(Json(pool.status()))
}

/// The warm runtime's state. With `waitMs`, waits until it is ready or failed
/// (at most that long), so the loading screen can wait without polling.
async fn warm_runtime(
    State(state): State<AppState>,
    Query(query): Query<WarmQuery>,
) -> Json<Value> {
    let Some(pool) = state.sessions.warm_runtime() else {
        return Json(json!({ "state": "off" }));
    };
    let wait = Duration::from_millis(query.wait_ms.unwrap_or(0).min(120_000));
    if wait.is_zero() {
        return Json(pool.status());
    }
    pool.hurry();
    Json(pool.wait_settled(wait).await)
}

async fn host_status(State(state): State<AppState>) -> Json<Value> {
    Json(state.sessions.status())
}

async fn read_environment(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    environment::read(state.sessions.runtime_home())
        .map(|entries| Json(json!({ "entries": entries })))
        .map_err(ApiError::bad_request)
}

/// The models a running runtime registered, as it answers them: the list
/// `set_model` accepts. The host keeps no list of its own.
async fn models(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    match state.sessions.runtime_models().await {
        Some(answer) => answer.map(Json),
        None => Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "models-unavailable",
            "The runtime is not ready yet",
            true,
        )),
    }
}

fn tools_path(sessions: &SessionManager) -> PathBuf {
    sessions.runtime_home().join("agent").join("tools.json")
}

fn read_json_file(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(|| json!({}))
}

/// The tools block of AppView: the user's choices (`tools.json`, the host's),
/// the image tool's report for this configuration, and `checking` until that
/// report arrived.
pub fn tools_view(sessions: &SessionManager) -> Value {
    let settings = read_tools_settings(&read_json_file(&tools_path(sessions)));
    let (report, state) = sessions
        .known_models()
        .map(|known| known.image_view())
        .unwrap_or((Value::Null, "checking"));
    json!({ "settings": settings, "report": report, "state": state })
}

/// AppView carries the configuration generation, the runtimes' models and the
/// tools, and is published again whenever a runtime answers for the current
/// configuration: no client polls or guesses when to read again.
pub fn connect_app_view(control: &Arc<control::ControlManager>, sessions: &Arc<SessionManager>) {
    let parts = sessions.clone();
    control.show_parts(move || app_parts(&parts));
    if let Some(known) = sessions.known_models() {
        let control = Arc::downgrade(control);
        known.on_change(move || {
            if let Some(control) = control.upgrade() {
                control.notify();
            }
        });
    }
}

/// What AppView shows besides the configuration queue: the configuration
/// generation, the runtimes' models for it, and the tools.
pub fn app_parts(sessions: &SessionManager) -> serde_json::Map<String, Value> {
    let mut parts = serde_json::Map::new();
    if let Some(known) = sessions.known_models() {
        parts.insert("configGeneration".into(), json!(known.generation()));
        parts.insert("models".into(), known.models_view());
    }
    parts.insert("tools".into(), tools_view(sessions));
    parts
}

async fn tools_snapshot(State(state): State<AppState>) -> Json<Value> {
    Json(tools_view(&state.sessions))
}

/// The tools settings in the shape every reader can rely on, whatever the file
/// holds: a missing file or section reads as the defaults the save path writes,
/// and a value the save path would refuse reads as its default. An unset
/// provider stays empty: which provider can be used is the image tool's answer.
fn read_tools_settings(value: &Value) -> Value {
    let image = value.get("image").unwrap_or(&Value::Null);
    let provider = image
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let model = image
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| valid_image_model(model))
        .unwrap_or("");
    let review = value
        .get("reviewTools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .filter(|tool| tool.is_string())
                .cloned()
                .collect::<Vec<_>>()
        })
        .filter(|tools| !tools.is_empty())
        .unwrap_or_else(|| vec![json!("generate_image")]);
    json!({ "image": image_tool_fields(image, provider, model), "reviewTools": review })
}

/// "Mark commits made by the agent" (Settings > Collaboration, off by default).
/// The jouzu-attribution extension reads this file at every shell tool call
/// and every run, so a change applies at once and nothing is restarted.
fn attribution_path(state: &AppState) -> PathBuf {
    state
        .sessions
        .runtime_home()
        .join("agent")
        .join("attribution.json")
}

/// `author` ("Commit as Jouzu Desktop") is kept as saved; the extension uses it
/// only while `enabled` is on.
fn read_attribution(path: &Path) -> Value {
    let saved = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let flag = |key: &str| {
        saved
            .as_ref()
            .and_then(|value| value.get(key))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    json!({ "enabled": flag("enabled"), "author": flag("author") })
}

async fn attribution_snapshot(State(state): State<AppState>) -> Json<Value> {
    Json(read_attribution(&attribution_path(&state)))
}

async fn update_attribution(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    // Either switch may be saved alone; the other keeps its saved value.
    let path = attribution_path(&state);
    let mut next = read_attribution(&path);
    let mut changed = false;
    for key in ["enabled", "author"] {
        match body.get(key) {
            None => {}
            Some(Value::Bool(value)) => {
                next[key] = json!(value);
                changed = true;
            }
            Some(_) => {
                return Err(ApiError::bad_request(format!(
                    "{key} must be true or false"
                )))
            }
        }
    }
    if !changed {
        return Err(ApiError::bad_request(
            "enabled or author must be true or false",
        ));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            ApiError::internal(format!("Could not create the agent folder: {error}"))
        })?;
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, format!("{next}\n"))
        .and_then(|_| std::fs::rename(&temp, &path))
        .map_err(|error| ApiError::internal(format!("Could not save the setting: {error}")))?;
    Ok(Json(read_attribution(&path)))
}

fn valid_image_model(model: &str) -> bool {
    model.len() <= 128
        && model.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_' | '/')
        })
}

/// The image settings with defaults for every field but the two the caller checked.
fn image_tool_fields(value: &Value, provider: &str, model: &str) -> Value {
    let enabled = value
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let size = value
        .get("size")
        .and_then(Value::as_str)
        .filter(|size| matches!(*size, "1K" | "2K" | "4K"))
        .unwrap_or("1K");
    let max_images = value
        .get("maxImages")
        .and_then(Value::as_u64)
        .map(|max| max.clamp(1, 10))
        .unwrap_or(3);
    json!({
        "enabled": enabled,
        "provider": provider,
        "model": model,
        "size": size,
        "maxImages": max_images,
    })
}

/// One saved choice, checked for its type and range only. Whether the choice
/// can be used is the image tool's answer (its report), not the host's.
fn image_tool_field(key: &str, value: &Value) -> Result<Value, ApiError> {
    let checked = match key {
        "enabled" => value.as_bool().map(Value::Bool),
        // Empty means "not chosen".
        "provider" => value
            .as_str()
            .map(str::trim)
            .filter(|provider| provider.len() <= 64 && !provider.chars().any(char::is_control))
            .map(|provider| json!(provider)),
        "model" => value
            .as_str()
            .filter(|model| valid_image_model(model))
            .map(|model| json!(model)),
        "size" => value
            .as_str()
            .filter(|size| matches!(*size, "1K" | "2K" | "4K"))
            .map(|size| json!(size)),
        "maxImages" => value
            .as_u64()
            .filter(|max| (1..=10).contains(max))
            .map(|max| json!(max)),
        _ => {
            return Err(ApiError::bad_request(format!(
                "{key} is not an image setting"
            )))
        }
    };
    checked.ok_or_else(|| ApiError::bad_request(format!("{key} is invalid")))
}

/// Save only the fields sent: turning the switch off sends `{ "enabled": false }`
/// and leaves every other choice as it was.
async fn update_tools(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let changes = body
        .get("image")
        .unwrap_or(&body)
        .as_object()
        .ok_or_else(|| ApiError::bad_request("image settings must be an object"))?;
    let mut checked = serde_json::Map::new();
    for (key, value) in changes {
        checked.insert(key.clone(), image_tool_field(key, value)?);
    }
    let path = tools_path(&state.sessions);
    let mut current = read_json_file(&path);
    if !current.is_object() {
        current = json!({});
    }
    if !current.get("image").is_some_and(Value::is_object) {
        current["image"] = json!({});
    }
    if let Some(image) = current["image"].as_object_mut() {
        image.extend(checked);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            ApiError::internal(format!("Could not create the tools folder: {error}"))
        })?;
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, format!("{current}\n"))
        .and_then(|_| std::fs::rename(&temp, &path))
        .map_err(|error| ApiError::internal(format!("Could not save tools: {error}")))?;
    // The image tool reads the file at every turn and call: nothing restarts.
    state.control.notify();
    Ok(Json(tools_view(&state.sessions)))
}

/// Check again: the image tool asks every added provider again, including one
/// whose refusal it remembered.
async fn refresh_tools(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let unavailable = || {
        ApiError::new(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "runtime-unavailable",
            "The runtime is not ready yet",
            true,
        )
    };
    let known = state.sessions.known_models().ok_or_else(unavailable)?;
    let runtime = state
        .sessions
        .warm_runtime()
        .and_then(|pool| pool.ready_runtime())
        .ok_or_else(unavailable)?;
    let generation = known.generation();
    let token = known.image_token(generation);
    if !runtime::warm::refresh_image_report(&runtime, &known, generation, &token, true).await {
        return Err(ApiError::new(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "tools-refresh-failed",
            "The image tool did not answer",
            true,
        ));
    }
    Ok(Json(tools_view(&state.sessions)))
}

async fn mcp_snapshot(State(state): State<AppState>) -> Json<Value> {
    let path = state.sessions.runtime_home().join("agent").join("mcp.json");
    let value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(|| json!({ "mcpServers": {} }));
    let servers = value
        .get("mcpServers")
        .and_then(Value::as_object)
        .map(|entries| {
            entries
                .iter()
                .map(|(name, config)| {
                    let url = config.get("url").and_then(Value::as_str);
                    let command = config.get("command").and_then(Value::as_str);
                    json!({
                        "name": name,
                        "transport": if url.is_some() { "HTTP" } else if command.is_some() { "Local" } else { "Unknown" },
                        "target": url.or(command).unwrap_or("Unknown target"),
                        "description": config.get("description").and_then(Value::as_str),
                        "exposure": config.get("exposure").and_then(Value::as_str).unwrap_or("deferred"),
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Json(json!({
        "path": path.to_string_lossy(),
        "exists": path.is_file(),
        "servers": servers,
    }))
}

async fn capabilities(
    State(state): State<AppState>,
    listener: Option<axum::Extension<web_access::Listener>>,
) -> Json<Value> {
    let scopes = state.web.scopes(
        listener
            .map(|value| value.0)
            .unwrap_or(web_access::Listener::Internal),
    );
    let default_workspace = default_workspace();
    Json(json!({
        "contract": "2026-11-12",
        "hostVersion": state.version,
        "runtimeKind": crate::runtime::adapter::pi::KIND,
        "features": ["chat", "sse", "replay", "prompts", "history-paging", "history-blocks", "models", "config", "tools", "mcp", "recovery", "deferred-sessions"],
        "scopes": scopes,
        "limits": { "maxUploadBytes": 26214400 },
        "defaultWorkspace": default_workspace,
    }))
}

/// The default workspace in the same form the workspace list uses. The folder
/// and its name live in one place (`session::default_workspace_path`), so the
/// capability cannot name a different spelling of it (#239).
fn default_workspace() -> Option<String> {
    crate::session::workspace_text(&crate::session::default_workspace_path()?)
}

#[derive(Deserialize)]
struct HistoryQuery {
    limit: Option<usize>,
    before: Option<u64>,
}

async fn history(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<Value>, ApiError> {
    let session = state.sessions.get(&id).ok_or_else(session_not_found)?;
    Ok(Json(
        session.history(query.limit.unwrap_or(200), query.before),
    ))
}

/// An image of a user message in the session's history, by the id the history
/// row gives it. History rows carry no image data, so every client (desktop
/// window or web) shows a message's images through this one route (#119).
async fn session_attachment(
    State(state): State<AppState>,
    AxumPath((id, attachment)): AxumPath<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let session = state.sessions.get(&id).ok_or_else(session_not_found)?;
    let (mime_type, data) = session.attachment(&attachment)?;
    Ok(Json(
        json!({ "id": attachment, "mimeType": mime_type, "data": data }),
    ))
}

/// A request the host could not serve leaves a line in host.log with what the
/// client was told, so no failure exists only in a UI that may not show it.
async fn log_failures(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let method = request.method().to_string();
    let path = request.uri().path().to_string();
    let response = next.run(request).await;
    if !response.status().is_server_error() {
        return response;
    }
    let status = response.status();
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, 64 * 1024)
        .await
        .unwrap_or_default();
    let error = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|value| value.get("error").cloned())
        .unwrap_or(Value::Null);
    log(
        &state.sessions.home(),
        "error",
        "request.failed",
        json!({ "method": method, "path": path, "status": status.as_u16(), "error": error }),
    );
    Response::from_parts(parts, axum::body::Body::from(bytes))
}

async fn require_auth(State(state): State<AppState>, request: Request, next: Next) -> Response {
    // On a web access listener the guard already authenticated the device; the
    // internal token is not accepted there.
    if matches!(listener_of(&request), web_access::Listener::Web { .. }) {
        return if request.extensions().get::<web_access::DeviceId>().is_some() {
            next.run(request).await
        } else {
            unauthorized("This device is not paired").into_response()
        };
    }
    if authorized(&state, request.headers()) {
        next.run(request).await
    } else {
        unauthorized("A valid host token is required").into_response()
    }
}

fn authorized(state: &AppState, headers: &HeaderMap) -> bool {
    if let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    {
        if let Some(token) = value.strip_prefix("Bearer ") {
            if token == state.token.as_str() {
                return true;
            }
        }
    }
    cookie_token(headers).is_some_and(|token| token == *state.token)
}

fn cookie_token(headers: &HeaderMap) -> Option<String> {
    let cookies = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in cookies.split(';') {
        let part = part.trim();
        if let Some(value) = part.strip_prefix(&format!("{COOKIE_NAME}=")) {
            return Some(value.to_string());
        }
    }
    None
}

async fn host_origin_guard(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    if let web_access::Listener::Web { local } = listener_of(&request) {
        return web_guard(state, local, request, next).await;
    }
    if allowed_host(&state, request.headers()) && allowed_origin(&state, request.headers()) {
        next.run(request).await
    } else {
        (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": { "code": "forbidden", "message": "Unknown Host or Origin", "retryable": false }
            })),
        )
            .into_response()
    }
}

fn allowed_host(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == format!("127.0.0.1:{}", state.port)
        || host == format!("localhost:{}", state.port)
        || host == format!("[::1]:{}", state.port)
}

fn allowed_origin(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        return true;
    };
    let origin = origin.to_ascii_lowercase();
    let allowed = [
        format!("http://127.0.0.1:{}", state.port),
        format!("http://localhost:{}", state.port),
        format!("http://[::1]:{}", state.port),
    ];
    allowed.iter().any(|value| value == &origin) || desktop_origin(&origin)
}

/// The desktop webview loads a local build; its origin is trusted for the data API
/// and nothing else. Remote pages are never trusted here.
fn desktop_origin(origin: &str) -> bool {
    matches!(origin, "tauri://localhost" | "http://tauri.localhost")
        // The dev shell loads Vite from 1420 while the host keeps its own origin.
        // Only debug builds accept that extra loopback origin.
        || (cfg!(debug_assertions)
            && matches!(
                origin,
                "http://localhost:1420"
                    | "http://127.0.0.1:1420"
                    | "http://localhost:1430"
                    | "http://127.0.0.1:1430"
            ))
}

fn apply_cors(response: &mut Response, origin: String) {
    if let Ok(value) = HeaderValue::from_str(&origin) {
        response
            .headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
    response
        .headers_mut()
        .insert(header::VARY, HeaderValue::from_static("origin"));
    response.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, PUT, DELETE, OPTIONS"),
    );
    response.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("authorization, content-type, last-event-id"),
    );
}

/// Answer the desktop webview preflight and label its responses. The host guard and
/// the token still decide every request.
async fn desktop_cors(_state: State<AppState>, request: Request, next: Next) -> Response {
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_ascii_lowercase())
        .filter(|value| desktop_origin(value));
    if request.method() == axum::http::Method::OPTIONS {
        let mut response = StatusCode::NO_CONTENT.into_response();
        if let Some(origin) = origin {
            apply_cors(&mut response, origin);
        }
        return response;
    }
    let mut response = next.run(request).await;
    if let Some(origin) = origin {
        apply_cors(&mut response, origin);
    }
    response
}

struct Unauthorized(&'static str);

impl IntoResponse for Unauthorized {
    fn into_response(self) -> Response {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": { "code": "unauthorized", "message": self.0, "retryable": true }
            })),
        )
            .into_response()
    }
}

fn unauthorized(message: &'static str) -> Unauthorized {
    Unauthorized(message)
}

async fn serve_index(state: &AppState) -> Response {
    match tokio::fs::read(state.dist.join("index.html")).await {
        Ok(bytes) => (
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            [(header::CACHE_CONTROL, "no-cache")],
            bytes,
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "index.html is missing from the dist directory",
        )
            .into_response(),
    }
}

async fn static_file(State(state): State<AppState>, uri: Uri) -> Response {
    let path = uri.path();
    let relative = percent_decode_str(path.trim_start_matches('/'))
        .decode_utf8_lossy()
        .into_owned();
    if relative.is_empty() || relative.ends_with('/') {
        return serve_index(&state).await;
    }
    let Some(file) = safe_join(&state.dist, &relative) else {
        // A client-side route has no extension; anything with one must be a real file.
        if Path::new(&relative).extension().is_none() {
            return serve_index(&state).await;
        }
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };
    if let Ok(mut handle) = tokio::fs::File::open(&file).await {
        let mut bytes = Vec::new();
        if handle.read_to_end(&mut bytes).await.is_ok() {
            return (
                [(header::CONTENT_TYPE, content_type(&file))],
                [(header::CACHE_CONTROL, "no-cache")],
                bytes,
            )
                .into_response();
        }
    }
    if Path::new(&relative).extension().is_none() {
        serve_index(&state).await
    } else {
        (StatusCode::NOT_FOUND, "Not found").into_response()
    }
}

fn safe_join(base: &Path, relative: &str) -> Option<PathBuf> {
    let candidate = Path::new(relative);
    if candidate.is_absolute()
        || candidate
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let file = base.join(candidate);
    let base = base.canonicalize().ok()?;
    let file = file.canonicalize().ok()?;
    file.starts_with(&base).then_some(file)
}

fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

fn query_map(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .filter_map(|part| {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            Some((
                percent_decode_str(key).decode_utf8_lossy().into_owned(),
                percent_decode_str(value).decode_utf8_lossy().into_owned(),
            ))
        })
        .collect()
}

/// RFC3339 timestamp for the discovery file; exported for tests.
pub fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[allow(dead_code)]
fn _keep_imports(_: DateTime<Utc>, _: Body) {}

// ---- Web access (issue #91) -------------------------------------------------

fn listener_of(request: &Request) -> web_access::Listener {
    request
        .extensions()
        .get::<web_access::Listener>()
        .copied()
        .unwrap_or(web_access::Listener::Internal)
}

fn peer_of(request: &Request) -> Option<std::net::IpAddr> {
    request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|info| info.0.ip())
}

fn device_cookie(headers: &HeaderMap) -> Option<String> {
    let cookies = headers.get(header::COOKIE)?.to_str().ok()?;
    let prefix = format!("{}=", web_access::DEVICE_COOKIE);
    cookies
        .split(';')
        .map(str::trim)
        .find_map(|part| part.strip_prefix(&prefix).map(str::to_string))
}

fn forbidden(message: &'static str) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": { "code": "forbidden", "message": message, "retryable": false } })),
    )
        .into_response()
}

/// Every request on a web access listener: the peer must be on the network that
/// listener serves, Host/Origin must name the listener, and everything except
/// the pairing page needs a paired device. A device's response stream ends as
/// soon as the device is revoked or its network stops being served.
async fn web_guard(
    state: AppState,
    local: std::net::SocketAddr,
    mut request: Request,
    next: Next,
) -> Response {
    let peer = peer_of(&request);
    let host_ok = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|host| web_access::WebAccess::host_allowed(local, host));
    let origin_ok = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .is_none_or(|origin| web_access::WebAccess::origin_allowed(local, origin));
    let Some(peer) = peer.filter(|peer| state.web.peer_allowed(local, *peer)) else {
        log(
            state.sessions.home(),
            "warn",
            "web.refused",
            json!({ "listener": local.to_string(), "peer": peer.map(|value| value.to_string()), "reason": "network" }),
        );
        return forbidden("This device is not on a network Jouzu allows");
    };
    if !host_ok || !origin_ok {
        log(
            state.sessions.home(),
            "warn",
            "web.refused",
            json!({ "listener": local.to_string(), "peer": peer.to_string(), "reason": "host-or-origin" }),
        );
        return forbidden("Unknown Host or Origin");
    }
    let path = request.uri().path().to_string();
    if path == "/pair" {
        return next.run(request).await;
    }
    let device = device_cookie(request.headers())
        .and_then(|cookie| state.web.authorize(&cookie, local, peer));
    let Some(device) = device else {
        return if path.starts_with("/v1/") || path == "/v1" {
            unauthorized("This device is not paired").into_response()
        } else {
            Redirect::to("/pair").into_response()
        };
    };
    request
        .extensions_mut()
        .insert(web_access::DeviceId(device.clone()));
    let response = next.run(request).await;
    let web = state.web.clone();
    let mut changes = web.subscribe();
    let (parts, body) = response.into_parts();
    let ended = async move {
        while changes.changed().await.is_ok() {
            if !web.still_allowed(&device, local, peer) {
                break;
            }
        }
    };
    use futures_util::StreamExt;
    let stream = body.into_data_stream().take_until(Box::pin(ended));
    Response::from_parts(parts, Body::from_stream(stream))
}

fn internal_only(listener: Option<axum::Extension<web_access::Listener>>) -> Result<(), Response> {
    match listener.map(|value| value.0) {
        Some(web_access::Listener::Web { .. }) => {
            Err(forbidden("Web access is managed only in Jouzu Desktop"))
        }
        _ => Ok(()),
    }
}

async fn web_access_snapshot(
    State(state): State<AppState>,
    listener: Option<axum::Extension<web_access::Listener>>,
) -> Response {
    if let Err(response) = internal_only(listener) {
        return response;
    }
    Json(state.web.snapshot()).into_response()
}

async fn update_web_access(
    State(state): State<AppState>,
    listener: Option<axum::Extension<web_access::Listener>>,
    Json(update): Json<web_access::Update>,
) -> Response {
    if let Err(response) = internal_only(listener) {
        return response;
    }
    let mode = update.mode;
    let networks = update.networks.clone();
    if let Err(message) = state.web.update(update) {
        return ApiError::new(StatusCode::BAD_REQUEST, "invalid-request", message, false)
            .into_response();
    }
    log(
        state.sessions.home(),
        "info",
        "web.scope",
        json!({ "mode": mode, "networks": networks }),
    );
    reconcile_web_access(&state).await;
    Json(state.web.snapshot()).into_response()
}

async fn start_web_pairing(
    State(state): State<AppState>,
    listener: Option<axum::Extension<web_access::Listener>>,
) -> Response {
    if let Err(response) = internal_only(listener) {
        return response;
    }
    match state.web.start_pairing() {
        Ok((code, lifetime)) => {
            log(
                state.sessions.home(),
                "info",
                "web.pairing.started",
                json!({}),
            );
            Json(json!({
                "code": code,
                "expiresInSeconds": lifetime.as_secs(),
                "links": state.web.pairing_urls(&code),
            }))
            .into_response()
        }
        Err(message) => {
            ApiError::new(StatusCode::CONFLICT, "invalid-request", message, false).into_response()
        }
    }
}

async fn cancel_web_pairing(
    State(state): State<AppState>,
    listener: Option<axum::Extension<web_access::Listener>>,
) -> Response {
    if let Err(response) = internal_only(listener) {
        return response;
    }
    state.web.cancel_pairing();
    StatusCode::NO_CONTENT.into_response()
}

async fn revoke_web_device(
    State(state): State<AppState>,
    listener: Option<axum::Extension<web_access::Listener>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(response) = internal_only(listener) {
        return response;
    }
    match state.web.revoke(Some(&id)) {
        Ok(true) => {
            log(
                state.sessions.home(),
                "info",
                "web.device.revoked",
                json!({ "device": id }),
            );
            Json(state.web.snapshot()).into_response()
        }
        Ok(false) => ApiError::new(
            StatusCode::NOT_FOUND,
            "invalid-request",
            "No such device",
            false,
        )
        .into_response(),
        Err(message) => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            message,
            false,
        )
        .into_response(),
    }
}

async fn revoke_all_web_devices(
    State(state): State<AppState>,
    listener: Option<axum::Extension<web_access::Listener>>,
) -> Response {
    if let Err(response) = internal_only(listener) {
        return response;
    }
    match state.web.revoke(None) {
        Ok(_) => {
            log(
                state.sessions.home(),
                "info",
                "web.device.revoked",
                json!({ "device": "all" }),
            );
            Json(state.web.snapshot()).into_response()
        }
        Err(message) => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            message,
            false,
        )
        .into_response(),
    }
}

/// `/pair` on a web access listener: with `?code=` it exchanges the code for a
/// device credential cookie; without one it shows a form to type the code.
async fn pair_device(State(state): State<AppState>, request: Request) -> Response {
    let web_access::Listener::Web { local } = listener_of(&request) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let headers = request.headers();
    let uri = request.uri();
    let Some(peer) = peer_of(&request) else {
        return forbidden("This device is not on a network Jouzu allows");
    };
    let query = query_map(uri.query().unwrap_or(""));
    let Some(code) = query.get("code").filter(|value| !value.trim().is_empty()) else {
        return pair_page(None);
    };
    let name = web_access::device_name(
        headers
            .get(header::USER_AGENT)
            .and_then(|value| value.to_str().ok()),
    );
    match state.web.complete_pairing(code, &name, local, peer) {
        Ok((credential, network)) => {
            log(
                state.sessions.home(),
                "info",
                "web.device.paired",
                json!({ "name": name, "network": network, "peer": peer.to_string() }),
            );
            let cookie = format!(
                "{}={credential}; HttpOnly; SameSite=Strict; Path=/; Max-Age=34560000",
                web_access::DEVICE_COOKIE
            );
            let mut response = Redirect::to("/").into_response();
            match HeaderValue::from_str(&cookie) {
                Ok(value) => {
                    response.headers_mut().insert(header::SET_COOKIE, value);
                    response
                        .headers_mut()
                        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                    response
                }
                Err(_) => forbidden("Pairing failed"),
            }
        }
        Err(error) => {
            log(
                state.sessions.home(),
                "warn",
                "web.pairing.failed",
                json!({ "peer": peer.to_string(), "reason": format!("{error:?}") }),
            );
            pair_page(Some(error.message()))
        }
    }
}

fn pair_page(error: Option<String>) -> Response {
    let escape = |text: &str| {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let error = error
        .map(|message| format!("<p class=\"error\" role=\"alert\">{}</p>", escape(&message)))
        .unwrap_or_default();
    let html = format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Pair with Jouzu</title>
<style>:root{{color-scheme:light dark;font-family:system-ui,sans-serif}}body{{margin:0;display:grid;place-items:center;min-height:100vh;padding:16px;box-sizing:border-box}}main{{max-width:360px;width:100%}}h1{{font-size:1.25rem}}p{{line-height:1.5;opacity:.85}}input,button{{font:inherit;padding:10px 12px;border-radius:8px;width:100%;box-sizing:border-box}}input{{border:1px solid #8886;letter-spacing:.2em;text-transform:uppercase}}button{{margin-top:12px;border:0;background:#2563eb;color:#fff}}.error{{color:#dc2626}}</style></head>
<body><main><h1>Pair this device with Jouzu</h1><p>In Jouzu Desktop, open Settings, Web access, and choose Pair a device. Enter the code shown there.</p>{error}
<form method="get" action="/pair"><label for="code">Pairing code</label><input id="code" name="code" autocomplete="one-time-code" autocapitalize="characters" maxlength="12" required autofocus><button type="submit">Pair</button></form></main></body></html>"#
    );
    let mut response = axum::response::Html(html).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

struct WebListener {
    stop: tokio::sync::oneshot::Sender<()>,
}

static WEB_LISTENERS: std::sync::OnceLock<
    tokio::sync::Mutex<HashMap<std::net::SocketAddr, WebListener>>,
> = std::sync::OnceLock::new();

/// Starts and stops web access listeners so they match the saved scope and the
/// current interface addresses. Safe to call at any time.
pub async fn reconcile_web_access(state: &AppState) {
    let listeners = WEB_LISTENERS.get_or_init(|| tokio::sync::Mutex::new(HashMap::new()));
    let mut listeners = listeners.lock().await;
    let desired = state.web.desired();
    let stale: Vec<std::net::SocketAddr> = listeners
        .keys()
        .filter(|address| !desired.contains(address))
        .copied()
        .collect();
    for address in stale {
        if let Some(listener) = listeners.remove(&address) {
            let _ = listener.stop.send(());
            log(
                state.sessions.home(),
                "info",
                "web.listener.stopped",
                json!({ "address": address.to_string() }),
            );
        }
    }
    let mut failures = HashMap::new();
    for address in &desired {
        if listeners.contains_key(address) {
            continue;
        }
        match tokio::net::TcpListener::bind(address).await {
            Ok(tcp) => {
                let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
                let app = router(state.clone()).layer(axum::Extension(web_access::Listener::Web {
                    local: *address,
                }));
                let home = state.sessions.home().to_path_buf();
                let served = *address;
                tokio::spawn(async move {
                    let result = axum::serve(
                        tcp,
                        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                    )
                    .with_graceful_shutdown(async move {
                        let _ = stopped.await;
                    })
                    .await;
                    if let Err(error) = result {
                        log(
                            &home,
                            "error",
                            "web.listener.failed",
                            json!({ "address": served.to_string(), "error": error.to_string() }),
                        );
                    }
                });
                log(
                    state.sessions.home(),
                    "info",
                    "web.listener.started",
                    json!({ "address": address.to_string() }),
                );
                listeners.insert(*address, WebListener { stop });
            }
            Err(error) => {
                log(
                    state.sessions.home(),
                    "error",
                    "web.listener.failed",
                    json!({ "address": address.to_string(), "error": error.to_string() }),
                );
                failures.insert(*address, error.to_string());
            }
        }
    }
    let serving: Vec<std::net::SocketAddr> = desired
        .iter()
        .filter(|address| listeners.contains_key(address))
        .copied()
        .collect();
    state.web.set_serving(serving, failures);
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn control_manager(home: &Path) -> Arc<control::ControlManager> {
        Arc::new(
            control::ControlManager::new(home, home, None, &home.join("data"), None)
                .expect("control manager"),
        )
    }

    fn state(dist: PathBuf) -> AppState {
        AppState {
            token: Arc::new("a".repeat(64)),
            port: 40123,
            dist: dist.clone(),
            started: Instant::now(),
            version: "0.1.0".to_string(),
            sessions: Arc::new(SessionManager::new(
                None,
                dist.clone(),
                dist.clone(),
                None,
                10,
                None,
            )),
            control: control_manager(&dist),
            events: events::EventHub::new(),
            web: Arc::new(web_access::WebAccess::disabled()),
        }
    }

    fn dist() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<html>Jouzu Host</html>").unwrap();
        std::fs::create_dir_all(dir.path().join("assets")).unwrap();
        std::fs::write(dir.path().join("assets/app.js"), "console.log(1)").unwrap();
        dir
    }

    async fn call(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, String) {
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, headers, String::from_utf8_lossy(&body).into_owned())
    }

    fn get(path: &str, host: &str) -> Request<Body> {
        Request::builder()
            .uri(path)
            .header(header::HOST, host)
            .body(Body::empty())
            .unwrap()
    }

    /// One raw HTTP/1.1 exchange over a real socket, so the web listener sees a
    /// real peer address. Returns the status line, headers and body as text.
    async fn raw(address: std::net::SocketAddr, path: &str, extra: &str) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n{extra}\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        let _ =
            tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response)).await;
        String::from_utf8_lossy(&response).into_owned()
    }

    fn set_cookie(response: &str) -> Option<String> {
        response.lines().find_map(|line| {
            let lower = line.to_ascii_lowercase();
            lower.starts_with("set-cookie:").then(|| {
                line["set-cookie:".len()..]
                    .trim()
                    .split(';')
                    .next()
                    .unwrap()
                    .to_string()
            })
        })
    }

    /// Issue #91 end to end over real sockets: off by default, local scope
    /// needs pairing, the internal token is refused on the web listener, a
    /// paired device works, revoking it refuses the next request and ends its
    /// open event stream, and turning access off stops the listener.
    #[tokio::test]
    async fn web_access_requires_pairing_and_revoke_ends_access() {
        let dir = dist();
        let home = tempfile::tempdir().unwrap();
        let mut state = state(dir.path().to_path_buf());
        state.web = Arc::new(web_access::WebAccess::load(home.path()));
        reconcile_web_access(&state).await;
        assert!(state.web.desired().is_empty(), "access is off by default");

        state
            .web
            .update(web_access::Update {
                mode: web_access::Mode::Local,
                networks: vec![],
            })
            .unwrap();
        reconcile_web_access(&state).await;
        let address = state.web.desired()[0];
        assert!(address.ip().is_loopback());

        // Unpaired: API refused, pages redirect to pairing, the internal token does not help.
        assert!(raw(address, "/v1/capabilities", "")
            .await
            .starts_with("HTTP/1.1 401"));
        let token = format!("Authorization: Bearer {}\r\n", "a".repeat(64));
        assert!(raw(address, "/v1/capabilities", &token)
            .await
            .starts_with("HTTP/1.1 401"));
        let index = raw(address, &format!("/?token={}", "a".repeat(64)), "").await;
        assert!(set_cookie(&index).is_none(), "{index}");
        assert!(raw(address, "/", "").await.contains("location: /pair"));
        // A foreign Host header is refused even from this computer.
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            stream
                .write_all(b"GET /pair HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut response = Vec::new();
            stream.read_to_end(&mut response).await.unwrap();
            assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 403"));
        }

        // Pair.
        let (code, _) = state.web.start_pairing().unwrap();
        assert!(raw(address, "/pair?code=WRONGWRO", "")
            .await
            .contains("not correct"));
        let paired = raw(
            address,
            &format!("/pair?code={code}"),
            "User-Agent: Firefox/120 (Windows)\r\n",
        )
        .await;
        let cookie = set_cookie(&paired).expect("device cookie");
        assert!(cookie.starts_with(web_access::DEVICE_COOKIE));
        let header = format!("Cookie: {cookie}\r\n");
        let capabilities = raw(address, "/v1/capabilities", &header).await;
        assert!(capabilities.starts_with("HTTP/1.1 200"), "{capabilities}");
        assert!(capabilities.contains("\"loopback\""));
        // A paired browser still cannot manage web access.
        assert!(raw(address, "/v1/web-access", &header)
            .await
            .starts_with("HTTP/1.1 403"));
        // The cookie means nothing on the internal listener.
        let internal = router(state.clone());
        let request = Request::builder()
            .uri("/v1/capabilities")
            .header(header::HOST, "127.0.0.1:40123")
            .header(header::COOKIE, cookie.clone())
            .body(Body::empty())
            .unwrap();
        assert_eq!(call(internal, request).await.0, StatusCode::UNAUTHORIZED);

        // Open an event stream, then revoke: the stream ends and the next request is refused.
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        {
            use tokio::io::AsyncWriteExt as _;
            let request = format!(
                "GET /v1/events HTTP/1.1\r\nHost: {address}\r\nAccept: text/event-stream\r\n{header}\r\n"
            );
            stream.write_all(request.as_bytes()).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let device = state.web.snapshot()["devices"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(state.web.revoke(Some(&device)).unwrap());
        {
            use tokio::io::AsyncReadExt as _;
            let mut response = Vec::new();
            let ended = tokio::time::timeout(Duration::from_secs(5), async {
                let mut buffer = [0u8; 4096];
                loop {
                    match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => {
                            response.extend_from_slice(&buffer[..read]);
                            // chunked transfer: the terminating chunk ends the stream
                            if response.ends_with(b"0\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
            })
            .await;
            assert!(ended.is_ok(), "the revoked device's event stream must end");
            assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 200"));
        }
        assert!(raw(address, "/v1/capabilities", &header)
            .await
            .starts_with("HTTP/1.1 401"));

        // Off: the listener closes.
        state
            .web
            .update(web_access::Update {
                mode: web_access::Mode::Off,
                networks: vec![],
            })
            .unwrap();
        reconcile_web_access(&state).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(tokio::net::TcpStream::connect(address).await.is_err());
    }

    #[tokio::test]
    async fn api_requires_a_token() {
        let dir = dist();
        let app = router(state(dir.path().to_path_buf()));
        let (status, _, body) = call(app, get("/v1/health", "127.0.0.1:40123")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(body.contains("unauthorized"));
    }

    /// The configuration routes: typed refusals, 202 with an id, the result in
    /// the app snapshot, and cancel of an unknown operation.
    #[tokio::test]
    async fn configuration_requests_are_queued_and_answered_in_the_snapshot() {
        let dir = dist();
        let app = router(state(dir.path().to_path_buf()));
        let post = |path: &str, body: &str| {
            Request::builder()
                .method("POST")
                .uri(path)
                .header(header::HOST, "127.0.0.1:40123")
                .header(header::AUTHORIZATION, format!("Bearer {}", "a".repeat(64)))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let authed_get = |path: &str| {
            Request::builder()
                .uri(path)
                .header(header::HOST, "127.0.0.1:40123")
                .header(header::AUTHORIZATION, format!("Bearer {}", "a".repeat(64)))
                .body(Body::empty())
                .unwrap()
        };
        let (status, _, body) = call(app.clone(), post("/v1/config/nope", "{}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(body.contains("config-unknown-kind"), "{body}");
        let (status, _, body) = call(
            app.clone(),
            post("/v1/config/provider-key", "{\"provider\":\"a\"}"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("config-invalid"), "{body}");
        let (status, _, body) = call(app.clone(), post("/v1/config/status", "not json")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("config-invalid"), "{body}");
        let (status, _, body) = call(
            app.clone(),
            post("/v1/config/operations/op-none/cancel", ""),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let (status, _, body) = call(app.clone(), post("/v1/config/status", "")).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let accepted: Value = serde_json::from_str(&body).unwrap();
        let id = accepted["operationId"].as_str().unwrap().to_string();
        let mut seen = Value::Null;
        for _ in 0..200 {
            let (_, _, body) = call(app.clone(), authed_get("/v1/app")).await;
            let view: Value = serde_json::from_str(&body).unwrap();
            if view["config"]["lastResult"]["status"]["operationId"] == id.as_str() {
                seen = view;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        // This host has no control program to run: the read fails with a reason.
        assert_eq!(
            seen["config"]["lastResult"]["status"]["ok"], false,
            "{seen}"
        );
        assert_eq!(
            seen["config"]["lastResult"]["status"]["code"], "config-unavailable",
            "{seen}"
        );
        let (status, _, _) =
            call(app.clone(), post("/v1/control", "{\"action\":\"status\"}")).await;
        assert_ne!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn bearer_and_cookie_are_accepted() {
        let dir = dist();
        let app = router(state(dir.path().to_path_buf()));
        let request = Request::builder()
            .uri("/v1/health")
            .header(header::HOST, "127.0.0.1:40123")
            .header(header::AUTHORIZATION, format!("Bearer {}", "a".repeat(64)))
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = call(app.clone(), request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("\"status\":\"ok\""));

        let request = Request::builder()
            .uri("/v1/sessions")
            .header(header::HOST, "127.0.0.1:40123")
            .header(header::COOKIE, format!("{COOKIE_NAME}={}", "a".repeat(64)))
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = call(app, request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("\"sessions\":[]"));
    }

    #[tokio::test]
    async fn token_is_exchanged_for_a_cookie_and_redirect() {
        let dir = dist();
        let app = router(state(dir.path().to_path_buf()));
        let path = format!("/?token={}", "a".repeat(64));
        let (status, headers, _) = call(app.clone(), get(&path, "127.0.0.1:40123")).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(headers.get(header::LOCATION).unwrap(), "/");
        let cookie = headers.get(header::SET_COOKIE).unwrap().to_str().unwrap();
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("SameSite=Lax"));

        let bad = call(app, get("/?token=wrong", "127.0.0.1:40123")).await;
        assert_eq!(bad.0, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn spa_and_assets_are_served() {
        let dir = dist();
        let app = router(state(dir.path().to_path_buf()));
        let (status, headers, body) = call(app.clone(), get("/", "127.0.0.1:40123")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Jouzu Host"));
        assert!(headers
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/html"));

        let (status, headers, body) =
            call(app.clone(), get("/assets/app.js", "127.0.0.1:40123")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("console.log"));
        assert!(headers
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/javascript"));

        let (status, _, body) =
            call(app, get("/sessions/some-client-route", "127.0.0.1:40123")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Jouzu Host"));
    }

    #[tokio::test]
    async fn unknown_host_and_origin_are_rejected() {
        let dir = dist();
        let app = router(state(dir.path().to_path_buf()));
        let (status, _, body) = call(app.clone(), get("/", "evil.example:40123")).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("forbidden"));

        let request = Request::builder()
            .uri("/v1/health")
            .header(header::HOST, "127.0.0.1:40123")
            .header(header::ORIGIN, "http://evil.example")
            .header(header::AUTHORIZATION, format!("Bearer {}", "a".repeat(64)))
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = call(app.clone(), request).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let request = Request::builder()
            .uri("/v1/health")
            .header(header::HOST, "127.0.0.1:40123")
            .header(header::ORIGIN, "http://localhost:1420")
            .header(header::AUTHORIZATION, format!("Bearer {}", "a".repeat(64)))
            .body(Body::empty())
            .unwrap();
        let (status, headers, _) = call(app.clone(), request).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|value| value.to_str().ok()),
            Some("http://localhost:1420")
        );

        let request = Request::builder()
            .uri("/v1/health")
            .header(header::HOST, "127.0.0.1:40123")
            .header(header::ORIGIN, "http://127.0.0.1:1430")
            .header(header::AUTHORIZATION, format!("Bearer {}", "a".repeat(64)))
            .body(Body::empty())
            .unwrap();
        let (status, headers, _) = call(app.clone(), request).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|value| value.to_str().ok()),
            Some("http://127.0.0.1:1430")
        );

        let request = Request::builder()
            .uri("/v1/health")
            .header(header::HOST, "127.0.0.1:40123")
            .header(header::ORIGIN, "http://127.0.0.1:40123")
            .header(header::AUTHORIZATION, format!("Bearer {}", "a".repeat(64)))
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = call(app, request).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[test]
    fn host_file_has_the_contract_shape_and_replaces_a_stale_file() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            host_file_path(home.path()),
            r#"{"schema":1,"hostVersion":"0.0.0","pid":1,"port":1,"token":"old","startedAt":"x"}"#,
        )
        .unwrap();
        let path = write_host_file(home.path(), 40123, "0.1.0").unwrap();
        let value: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(value["schema"], 2);
        assert_eq!(value["hostVersion"], "0.1.0");
        assert_eq!(value["build"], BUILD_ID);
        assert_eq!(value["port"], 40123);
        assert!(
            value.get("token").is_none(),
            "the token is never written (#130)"
        );
        assert!(value["startedAt"].as_str().unwrap().contains('T'));

        remove_host_file(home.path(), 40123);
        assert!(!host_file_path(home.path()).exists());
    }

    #[test]
    fn logging_never_contains_the_token() {
        let home = tempfile::tempdir().unwrap();
        log(home.path(), "info", "start", json!({ "port": 40123 }));
        let text = std::fs::read_to_string(home.path().join("logs/host.log")).unwrap();
        assert!(text.contains("\"event\":\"start\""));
        assert!(!text.contains(&"a".repeat(64)));
    }

    #[tokio::test]
    async fn wrong_bearer_is_rejected() {
        let dir = dist();
        let app = router(state(dir.path().to_path_buf()));
        let request = Request::builder()
            .uri("/v1/health")
            .header(header::HOST, "127.0.0.1:40123")
            .header(header::AUTHORIZATION, format!("Bearer {}", "b".repeat(64)))
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = call(app, request).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(body.contains("unauthorized"));
    }

    #[tokio::test]
    async fn a_bad_query_token_sets_no_cookie() {
        let dir = dist();
        let app = router(state(dir.path().to_path_buf()));
        let (status, headers, _) = call(app, get("/?token=wrong", "127.0.0.1:40123")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(headers.get(header::SET_COOKIE).is_none());
    }

    #[tokio::test]
    async fn path_traversal_never_serves_files_outside_dist() {
        let dir = dist();
        let app = router(state(dir.path().to_path_buf()));
        for path in [
            "/../host.json",
            "/%2e%2e/host.json",
            "/assets/%2e%2e/%2e%2e/host.json",
            "/assets/..%2f..%2fhost.json",
        ] {
            let (status, _, body) = call(app.clone(), get(path, "127.0.0.1:40123")).await;
            assert!(
                status == StatusCode::NOT_FOUND || status == StatusCode::FORBIDDEN,
                "{path} returned {status}"
            );
            assert!(!body.contains("hostVersion"), "{path} leaked a file");
        }
    }

    #[tokio::test]
    async fn a_missing_asset_is_404_but_the_spa_still_falls_back() {
        let dir = dist();
        let app = router(state(dir.path().to_path_buf()));
        let (status, _, _) = call(app.clone(), get("/assets/missing.js", "127.0.0.1:40123")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, body) = call(app, get("/no/such/route", "127.0.0.1:40123")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Jouzu Host"));
    }

    #[test]
    fn a_live_lock_refuses_a_second_host_and_keeps_host_json() {
        let home = tempfile::tempdir().unwrap();
        write_host_file(home.path(), 40123, "0.1.0").unwrap();
        let first = HostLock::acquire(home.path()).unwrap();
        let before = std::fs::read(host_file_path(home.path())).unwrap();
        let error = HostLock::acquire(home.path()).unwrap_err();
        assert!(error.contains("already running"), "{error}");
        assert!(error.contains("40123"), "{error}");
        let after = std::fs::read(host_file_path(home.path())).unwrap();
        assert_eq!(before, after);
        drop(first);
        assert!(!host_lock_path(home.path()).exists());
    }

    #[test]
    fn a_stale_lock_is_replaced_and_removed_on_exit() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(host_lock_path(home.path()), b"").unwrap();
        let lock = HostLock::acquire(home.path()).unwrap();
        assert!(host_lock_path(home.path()).exists());
        drop(lock);
        assert!(!host_lock_path(home.path()).exists());
    }

    #[test]
    fn clean_exit_removes_host_json_and_lock() {
        let home = tempfile::tempdir().unwrap();
        write_host_file(home.path(), 40124, "0.1.0").unwrap();
        let lock = HostLock::acquire(home.path()).unwrap();
        assert!(host_file_path(home.path()).exists());
        assert!(host_lock_path(home.path()).exists());
        remove_host_file(home.path(), 40124);
        assert!(!host_file_path(home.path()).exists());
        drop(lock);
        assert!(!host_lock_path(home.path()).exists());
    }
    #[test]
    fn only_one_of_two_concurrent_acquires_wins() {
        let home = std::sync::Arc::new(tempfile::tempdir().unwrap().keep());
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let home = home.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                HostLock::acquire(&home)
            }));
        }
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(results.iter().filter(|result| result.is_err()).count(), 1);
        drop(results);
        let _ = std::fs::remove_dir_all(home.as_path());
    }

    /// Reopening the app right after a Force Quit: the previous window's host is still
    /// stopping. The new host waits for it to let go and then starts, instead of failing.
    #[cfg(not(windows))]
    #[test]
    fn a_window_host_waits_for_the_previous_host_to_let_go() {
        let home = tempfile::tempdir().unwrap();
        let previous = HostLock::acquire(home.path()).unwrap();
        let path = home.path().to_path_buf();
        let (taken, waited) = std::sync::mpsc::channel();
        let next = std::thread::spawn(move || {
            let lock = HostLock::acquire_after_previous(&path);
            let _ = taken.send(());
            lock
        });
        assert!(
            waited
                .recv_timeout(std::time::Duration::from_millis(300))
                .is_err(),
            "the lock was taken while the previous host held it"
        );
        drop(previous);
        let lock = next.join().unwrap().unwrap();
        assert!(host_lock_path(home.path()).exists());
        drop(lock);
        assert!(!host_lock_path(home.path()).exists());
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use crate::session::{Attachment, IdleLimits, RuntimeSpec, SessionManager, Status};
    use axum::http::{Method, Request};
    use http_body_util::BodyExt;
    use std::{
        path::PathBuf,
        sync::Arc,
        time::{Duration, Instant},
    };
    use tokio::sync::mpsc;
    use tower::ServiceExt;

    fn fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("fake-runtime.mjs")
    }

    fn manager_with_spec(
        spec: RuntimeSpec,
        replay: usize,
    ) -> (Arc<SessionManager>, tempfile::TempDir, tempfile::TempDir) {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let manager = Arc::new(SessionManager::new(
            Some(spec),
            home.path().to_path_buf(),
            home.path().join("data"),
            None,
            replay,
            None,
        ));
        (manager, home, workspace)
    }

    fn manager_with_env(
        replay: usize,
        env: &[(&str, &str)],
    ) -> (Arc<SessionManager>, tempfile::TempDir, tempfile::TempDir) {
        let mut spec = RuntimeSpec::node_script(&fixture());
        spec.env.extend(
            env.iter()
                .map(|(key, value)| ((*key).to_string(), (*value).to_string())),
        );
        manager_with_spec(spec, replay)
    }

    #[cfg(windows)]
    fn kill_tree(pid: u32) {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .output();
    }

    #[cfg(unix)]
    fn kill_tree(pid: u32) {
        let _ = std::process::Command::new("pkill")
            .args(["-KILL", "-P", &pid.to_string()])
            .output();
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .output();
    }

    async fn wait_until<F>(mut check: F)
    where
        F: FnMut() -> bool,
    {
        for _ in 0..240 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("condition was not reached");
    }

    fn slow_manager(replay: usize) -> (Arc<SessionManager>, tempfile::TempDir, tempfile::TempDir) {
        let mut spec = RuntimeSpec::node_script(&fixture());
        spec.env
            .push(("FAKE_RUNTIME_START_DELAY_MS".into(), "2000".into()));
        manager_with_spec(spec, replay)
    }

    fn manager(replay: usize) -> (Arc<SessionManager>, tempfile::TempDir, tempfile::TempDir) {
        manager_with_spec(RuntimeSpec::node_script(&fixture()), replay)
    }

    fn app(manager: Arc<SessionManager>) -> Router {
        let home = std::env::temp_dir();
        AppState {
            token: Arc::new("a".repeat(64)),
            port: 40123,
            dist: home.clone(),
            started: Instant::now(),
            version: "0.1.0".to_string(),
            sessions: manager,
            control: Arc::new(
                control::ControlManager::new(&home, &home, None, &home.join("data"), None)
                    .expect("control manager"),
            ),
            events: events::EventHub::new(),
            web: Arc::new(web_access::WebAccess::disabled()),
        }
        .pipe(router)
    }

    trait Pipe: Sized {
        fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
            f(self)
        }
    }
    impl Pipe for AppState {}

    fn request(method: Method, uri: &str) -> axum::http::request::Builder {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "127.0.0.1:40123")
            .header(header::AUTHORIZATION, format!("Bearer {}", "a".repeat(64)))
    }

    async fn call(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, String) {
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, headers, String::from_utf8_lossy(&body).into_owned())
    }

    #[tokio::test]
    async fn capabilities_report_the_phase_c_contract() {
        let (manager, _home, _workspace) = manager(50);
        let app = app(manager);
        let response = call(
            app,
            request(Method::GET, "/v1/capabilities")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(response.0, StatusCode::OK);
        let body: Value = serde_json::from_str(&response.2).unwrap();
        assert_eq!(body["contract"], "2026-11-12");
        assert_eq!(body["runtimeKind"], "pi");
        assert!(body["features"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "recovery"));
    }

    #[tokio::test]
    async fn a_slow_spawn_does_not_block_health_or_list() {
        let (manager, _home, workspace) = slow_manager(50);
        let app = app(manager);
        let body = json!({ "workspacePath": workspace.path() });
        let created = call(
            app.clone(),
            request(Method::POST, "/v1/sessions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await;
        assert_eq!(created.0, StatusCode::ACCEPTED, "{}", created.2);

        let started = Instant::now();
        let health = call(
            app.clone(),
            request(Method::GET, "/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(health.0, StatusCode::OK, "{}", health.2);
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "health took {:?}",
            started.elapsed()
        );

        let started = Instant::now();
        let list = call(
            app,
            request(Method::GET, "/v1/sessions")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(list.0, StatusCode::OK, "{}", list.2);
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "list took {:?}",
            started.elapsed()
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_crashed_idle_runtime_recovers_without_restart() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        // A window shows it: a runtime that dies under a session nobody uses
        // is replaced only when it is used again (see the unix test).
        let _stream = manager.connect_client("window");
        manager.hold("window", &session.id);
        wait_status(&session, Status::Idle).await;
        let previous = session.runtime_pid().expect("runtime pid");
        kill_tree(previous);
        wait_until(|| {
            session.status() == Status::Idle
                && session.runtime_pid().is_some_and(|pid| pid != previous)
        })
        .await;
        assert_eq!(session.status(), Status::Idle);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_crash_during_a_turn_keeps_one_user_message() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("client-1", "hello").unwrap();
        wait_status(&session, Status::Running).await;
        let previous = session.runtime_pid().expect("runtime pid");
        kill_tree(previous);
        wait_until(|| {
            session.status() == Status::Idle
                && session.runtime_pid().is_some_and(|pid| pid != previous)
        })
        .await;
        let history = session.history(200, None);
        let users = history["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["kind"] == "user")
            .count();
        assert_eq!(users, 1, "{history}");
    }

    #[tokio::test]
    async fn a_restarted_runtime_accepts_a_new_prompt() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("before-crash", "hello").unwrap();
        wait_status(&session, Status::Running).await;
        let previous = session.runtime_pid().expect("runtime pid");
        kill_tree(previous);
        wait_until(|| {
            session.status() == Status::Idle
                && session.runtime_pid().is_some_and(|pid| pid != previous)
        })
        .await;
        let state = session
            .request(json!({ "type": "get_state" }), Duration::from_secs(2))
            .await;
        assert!(
            state.is_ok(),
            "recovered runtime did not answer get_state: {state:?}"
        );
        session.send("after-crash", "again").unwrap();
        wait_until(|| {
            session.history(50, None)["messages"]
                .as_array()
                .is_some_and(|rows| {
                    rows.iter()
                        .any(|row| row["kind"] == "assistant" && row["text"] == "again")
                })
        })
        .await;
    }

    #[tokio::test]
    async fn a_restart_releases_the_flow_hold_once() {
        let log = tempfile::NamedTempFile::new().unwrap();
        let log_path = log.path().to_str().unwrap().to_string();
        let (manager, _home, workspace) = manager_with_env(
            50,
            &[
                ("FAKE_RUNTIME_PROMPT_LOG", &log_path),
                ("FAKE_RUNTIME_DELAY_MS", "1000"),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("before-crash", "hello").unwrap();
        wait_until(|| std::fs::read_to_string(&log_path).is_ok_and(|text| text.contains("hello")))
            .await;
        let previous = session.runtime_pid().expect("runtime pid");
        kill_tree(previous);
        wait_until(|| {
            session.status() == Status::Idle
                && session.runtime_pid().is_some_and(|pid| pid != previous)
        })
        .await;
        let prompts = std::fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = prompts.lines().collect();
        assert_eq!(lines, vec!["hello", "/flow clear"], "{prompts}");
    }

    #[tokio::test]
    async fn the_hosts_own_flow_release_is_tagged_and_answered_after_its_reply() {
        let log = tempfile::NamedTempFile::new().unwrap();
        let log_path = log.path().to_str().unwrap().to_string();
        let (manager, _home, workspace) = manager_with_env(
            50,
            &[
                ("FAKE_RUNTIME_PROMPT_LOG", &log_path),
                ("FAKE_RUNTIME_DELAY_MS", "1000"),
                ("FAKE_RUNTIME_FLOW_NOTICES", "1"),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("before-crash", "hello").unwrap();
        wait_until(|| std::fs::read_to_string(&log_path).is_ok_and(|text| text.contains("hello")))
            .await;
        let (_, crashed_at) = session.events_after(0);
        let previous = session.runtime_pid().expect("runtime pid");
        kill_tree(previous);
        wait_until(|| {
            session.status() == Status::Idle
                && session.runtime_pid().is_some_and(|pid| pid != previous)
                && session
                    .events_after(crashed_at)
                    .0
                    .iter()
                    .any(|event| event.event == "session.command_done")
        })
        .await;
        let flow: Vec<String> = session
            .events_after(crashed_at)
            .0
            .iter()
            .filter(|event| {
                event.event == "session.notice" || event.event == "session.command_done"
            })
            .map(|event| match event.event.as_str() {
                "session.notice" => format!(
                    "notice[{}]:{}",
                    event.data["command"]["origin"].as_str().unwrap_or("-"),
                    event.data["message"]
                        .as_str()
                        .unwrap_or("")
                        .split(':')
                        .next()
                        .unwrap_or("")
                ),
                _ => format!(
                    "done[{}]:{}:{}",
                    event.data["origin"].as_str().unwrap_or(""),
                    event.data["text"].as_str().unwrap_or(""),
                    event.data["success"]
                ),
            })
            .collect();
        // The recovery announcement runs on its own in the runtime, so it can land
        // before or inside the release's window; only its place before the reply counts.
        assert!(
            flow[0].ends_with(":Flow control is holding automated work"),
            "{flow:?}"
        );
        assert_eq!(
            flow[1..],
            [
                "notice[host]:Flow clear released 1 request hold. Receipt evidence was preserved. Continue with a new message.",
                "done[host]:/flow clear:true",
            ],
            "{flow:?}"
        );
    }

    #[tokio::test]
    async fn a_queued_follow_up_is_listed_after_the_reply_it_waited_for() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("first", "one").unwrap();
        wait_until(|| {
            session.history(50, None)["messages"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["kind"] == "assistant"))
        })
        .await;
        session.send("second", "two").unwrap();
        wait_until(|| {
            session.status() == Status::Idle
                && session.history(50, None)["messages"]
                    .as_array()
                    .is_some_and(|rows| rows.len() == 4)
        })
        .await;
        let history = session.history(50, None);
        let mut rows: Vec<String> = history["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                format!(
                    "{}:{}",
                    row["kind"].as_str().unwrap_or(""),
                    row["text"].as_str().unwrap_or("")
                )
            })
            .collect();
        rows.reverse();
        assert_eq!(
            rows,
            vec!["user:one", "assistant:one", "user:two", "assistant:two"],
            "{history}"
        );
        assert!(history["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row.get("queued").is_none()));
    }

    #[tokio::test]
    async fn a_queued_follow_up_is_listed_after_the_partial_reply() {
        let (manager, _home, workspace) = manager_with_env(50, &[("FAKE_RUNTIME_DELAY_MS", "150")]);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("first", "one").unwrap();
        wait_until(|| {
            session.history(50, None)["messages"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["partial"] == true))
        })
        .await;
        session.send("second", "two").unwrap();
        let history = session.history(50, None);
        let mut rows: Vec<String> = history["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                format!(
                    "{}{}",
                    row["kind"].as_str().unwrap_or(""),
                    if row["partial"] == true { "*" } else { "" }
                )
            })
            .collect();
        rows.reverse();
        // A waiting message is in the queue, not yet in the conversation.
        assert_eq!(rows, vec!["user", "assistant*"], "{history}");
        let queue = session.summary()["queue"].clone();
        assert_eq!(queue.as_array().map(Vec::len), Some(1), "{queue}");
        assert_eq!(queue[0]["text"], "two");
    }

    fn conversation(session: &crate::session::Session) -> Vec<String> {
        let mut rows: Vec<String> = session.history(200, None)["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                format!(
                    "{}:{}",
                    row["kind"].as_str().unwrap_or(""),
                    row["text"].as_str().unwrap_or("")
                )
            })
            .collect();
        rows.reverse();
        rows
    }

    fn queue_texts(session: &crate::session::Session) -> Vec<String> {
        session.summary()["queue"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["text"].as_str().unwrap_or("").to_string())
            .collect()
    }

    #[tokio::test]
    async fn a_message_sent_during_a_run_steers_it_once_in_order() {
        let prompts = tempfile::NamedTempFile::new().unwrap();
        let prompt_log = prompts.path().to_str().unwrap().to_string();
        let (manager, _home, workspace) = manager_with_env(
            200,
            &[
                ("FAKE_RUNTIME_STEPS", "3"),
                ("FAKE_RUNTIME_DELAY_MS", "60"),
                ("FAKE_RUNTIME_PROMPT_LOG", &prompt_log),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("first", "one").unwrap();
        wait_until(|| {
            session.history(50, None)["messages"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["kind"] == "assistant"))
        })
        .await;
        let receipt = session.send("second", "two").unwrap();
        assert_eq!(receipt["waiting"], true, "{receipt}");
        session.send("third", "three").unwrap();
        assert_eq!(queue_texts(&session), vec!["two", "three"]);
        // Sending the same message again (a reconnecting client) changes nothing.
        session.send("second", "two").unwrap();
        wait_until(|| session.status() == Status::Idle && queue_texts(&session).is_empty()).await;
        let rows = conversation(&session);
        let users: Vec<&String> = rows.iter().filter(|row| row.starts_with("user:")).collect();
        assert_eq!(
            users,
            vec!["user:one", "user:two", "user:three"],
            "{rows:?}"
        );
        // Each steered message sits between replies of the same run, in order.
        let two = rows.iter().position(|row| row == "user:two").unwrap();
        let three = rows.iter().position(|row| row == "user:three").unwrap();
        assert!(
            !rows[two - 1].starts_with("user:") && !rows[three - 1].starts_with("user:"),
            "{rows:?}"
        );
        assert!(rows.last().unwrap().starts_with("assistant:"), "{rows:?}");
        // They went in as steer, not as new prompts.
        let sent = std::fs::read_to_string(&prompt_log).unwrap();
        assert_eq!(sent.lines().collect::<Vec<_>>(), vec!["one"], "{sent}");
    }

    #[tokio::test]
    async fn a_message_sent_before_the_first_reply_steers_the_next_step() {
        // The runtime takes waiting steers once more just before its first model
        // call; a steer handed over then would join the first message. It must
        // wait for the first reply to start, and land as step 2.
        let prompts = tempfile::NamedTempFile::new().unwrap();
        let prompt_log = prompts.path().to_str().unwrap().to_string();
        let (manager, _home, workspace) = manager_with_env(
            200,
            &[
                ("FAKE_RUNTIME_STEPS", "2"),
                ("FAKE_RUNTIME_DELAY_MS", "150"),
                ("FAKE_RUNTIME_PROMPT_LOG", &prompt_log),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("first", "one").unwrap();
        wait_until(|| session.status() == Status::Running).await;
        let receipt = session.send("second", "two").unwrap();
        assert_eq!(receipt["waiting"], true, "{receipt}");
        wait_until(|| session.status() == Status::Idle && queue_texts(&session).is_empty()).await;
        let rows = conversation(&session);
        let one = rows.iter().position(|row| row == "user:one").unwrap();
        let two = rows.iter().position(|row| row == "user:two").unwrap();
        assert!(
            rows[one + 1].starts_with("assistant:"),
            "the first message is answered on its own: {rows:?}"
        );
        assert!(
            two > one + 1 && !rows[two - 1].starts_with("user:"),
            "{rows:?}"
        );
        let sent = std::fs::read_to_string(&prompt_log).unwrap();
        assert_eq!(
            sent.lines().collect::<Vec<_>>(),
            vec!["one"],
            "it went in as steer: {sent}"
        );
    }

    #[tokio::test]
    async fn a_steer_still_on_its_way_when_the_run_ends_is_used_once() {
        // The runtime queues a steer only after its input handlers ran, and it
        // handles other commands meanwhile. A run that ends while a steer is on
        // its way must not take back an empty queue and start the message as a
        // new turn too: the steer lands later and the message would run twice.
        let prompts = tempfile::NamedTempFile::new().unwrap();
        let prompt_log = prompts.path().to_str().unwrap().to_string();
        let (manager, _home, workspace) = manager_with_env(
            200,
            &[
                ("FAKE_RUNTIME_STEPS", "1"),
                ("FAKE_RUNTIME_DELAY_MS", "40"),
                ("FAKE_RUNTIME_STEER_DELAY_MS", "400"),
                ("FAKE_RUNTIME_PROMPT_LOG", &prompt_log),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("first", "one").unwrap();
        wait_until(|| session.status() == Status::Running).await;
        session.send("second", "two").unwrap();
        wait_until(|| session.status() == Status::Idle && queue_texts(&session).is_empty()).await;
        tokio::time::sleep(Duration::from_millis(800)).await;
        wait_until(|| session.status() == Status::Idle).await;
        let rows = conversation(&session);
        assert_eq!(
            rows.iter().filter(|row| *row == "user:two").count(),
            1,
            "{rows:?}"
        );
        let sent = std::fs::read_to_string(&prompt_log).unwrap();
        let runs = sent.lines().count();
        assert!(runs <= 2, "{sent}");
    }

    #[tokio::test]
    async fn a_stop_before_the_run_starts_still_stops_that_run() {
        // The runtime awaits its input handlers before the agent run exists; an
        // abort in that window is a no-op there, so the host repeats it.
        let (manager, _home, workspace) = manager_with_env(
            50,
            &[
                ("FAKE_RUNTIME_INPUT_DELAY_MS", "300"),
                ("FAKE_RUNTIME_DELAY_MS", "200"),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let (_, before) = session.events_after(0);
        session.send("early", "hello").unwrap();
        wait_until(|| session.status() == Status::Running).await;
        assert_eq!(
            session.cancel_message("early").unwrap()["status"],
            "cancelling"
        );
        wait_until(|| session.status() == Status::Idle).await;
        let events = session.events_after(before).0;
        let end = events
            .iter()
            .find(|event| event.event == "turn.end")
            .expect("turn.end");
        assert_eq!(end.data["status"], "interrupted", "{:?}", end.data);
        let rows = conversation(&session);
        // At most what was already on its way when the repeated abort arrived.
        assert!(!rows.contains(&"assistant:hello".to_string()), "{rows:?}");
    }

    #[tokio::test]
    async fn stop_takes_steered_messages_back_and_continue_sends_them_once() {
        let prompts = tempfile::NamedTempFile::new().unwrap();
        let prompt_log = prompts.path().to_str().unwrap().to_string();
        let (manager, _home, workspace) = manager_with_env(
            200,
            &[
                ("FAKE_RUNTIME_STEPS", "2"),
                ("FAKE_RUNTIME_HANG_TOOL", "1"),
                ("FAKE_RUNTIME_PROMPT_LOG", &prompt_log),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("first", "one").unwrap();
        wait_until(|| {
            session.history(50, None)["messages"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["kind"] == "assistant"))
        })
        .await;
        session.send("second", "two").unwrap();
        // The tool never finishes, so the run never reaches a step boundary.
        tokio::time::sleep(Duration::from_millis(300)).await;
        session.interrupt().unwrap();
        wait_until(|| session.status() == Status::Idle).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let summary = session.summary();
        assert_eq!(queue_texts(&session), vec!["two"], "{summary}");
        assert_eq!(summary["queue"][0]["state"], "returned", "{summary}");
        // A client that attaches now (a reopened window) sees the same queue.
        let snapshot = session.snapshot_event().data;
        assert_eq!(snapshot["queue"], summary["queue"], "{snapshot}");
        assert!(
            snapshot.get("failedTurn").is_some() && snapshot.get("firstOutput").is_some(),
            "{snapshot}"
        );
        assert!(!conversation(&session).contains(&"user:two".to_string()));
        session.continue_queue().unwrap();
        // It runs as its own turn now (this fixture's runs wait on a tool).
        wait_until(|| {
            queue_texts(&session).is_empty()
                && std::fs::read_to_string(&prompt_log).is_ok_and(|text| text.lines().count() == 2)
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let rows = conversation(&session);
        assert_eq!(
            rows.iter().filter(|row| *row == "user:two").count(),
            1,
            "{rows:?}"
        );
        let sent = std::fs::read_to_string(&prompt_log).unwrap();
        assert_eq!(
            sent.lines().collect::<Vec<_>>(),
            vec!["one", "two"],
            "{sent}"
        );
    }

    /// A run the runtime started itself (Flow continuing its work) is the
    /// session's run like any other: it streams, it is shown, and a message
    /// sent during it is steered into it, never written as a new prompt (which
    /// the runtime refuses: "Agent is already processing").
    #[tokio::test]
    async fn a_message_sent_during_a_run_the_runtime_started_steers_it() {
        let prompts = tempfile::NamedTempFile::new().unwrap();
        let prompt_log = prompts.path().to_str().unwrap().to_string();
        let steers = tempfile::NamedTempFile::new().unwrap();
        let steer_log = steers.path().to_str().unwrap().to_string();
        let (manager, _home, workspace) = manager_with_env(
            200,
            &[
                ("FAKE_RUNTIME_SELF_RUN", "ready"),
                (
                    "FAKE_RUNTIME_SELF_RUN_TEXT",
                    "flow continues with task two of its list",
                ),
                ("FAKE_RUNTIME_DELAY_MS", "40"),
                ("FAKE_RUNTIME_PROMPT_LOG", &prompt_log),
                ("FAKE_RUNTIME_STEER_LOG", &steer_log),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_until(|| session.summary()["activeTurn"]["origin"] == "runtime").await;
        let summary = session.summary();
        assert_eq!(summary["status"], "running", "{summary}");
        assert!(
            summary["activeTurn"]["clientMessageId"].is_null(),
            "{summary}"
        );
        let receipt = session.send("mine", "hello").unwrap();
        assert_eq!(receipt["waiting"], true, "a run is in progress: {receipt}");
        wait_until(|| session.status() == Status::Idle && queue_texts(&session).is_empty()).await;
        let summary = session.summary();
        assert!(
            summary["activeTurn"].is_null() && summary["failedTurn"].is_null(),
            "{summary}"
        );
        let rows = conversation(&session);
        assert_eq!(
            rows.first().map(String::as_str),
            Some("assistant:flow continues with task two of its list"),
            "its reply is in history: {rows:?}"
        );
        assert_eq!(
            rows.iter().filter(|row| *row == "user:hello").count(),
            1,
            "{rows:?}"
        );
        assert_eq!(
            rows.last().map(String::as_str),
            Some("assistant:hello"),
            "{rows:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&steer_log)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            vec!["hello"]
        );
        assert_eq!(
            std::fs::read_to_string(&prompt_log).unwrap_or_default(),
            "",
            "never a prompt"
        );
    }

    /// The runtime starts a run of its own while the user's prompt is still in
    /// its input handlers. The prompt did not start that run; the runtime
    /// refuses it, and the message is steered into that run instead of failing.
    #[tokio::test]
    async fn a_prompt_that_loses_to_a_run_the_runtime_started_is_steered() {
        let steers = tempfile::NamedTempFile::new().unwrap();
        let steer_log = steers.path().to_str().unwrap().to_string();
        let (manager, _home, workspace) = manager_with_env(
            200,
            &[
                ("FAKE_RUNTIME_SELF_RUN", "prompt"),
                (
                    "FAKE_RUNTIME_SELF_RUN_TEXT",
                    "flow work that was already scheduled",
                ),
                ("FAKE_RUNTIME_INPUT_DELAY_MS", "300"),
                ("FAKE_RUNTIME_DELAY_MS", "40"),
                ("FAKE_RUNTIME_STEER_LOG", &steer_log),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut events = session.subscribe();
        let reader = tokio::spawn(async move {
            while let Ok(event) = events.recv().await {
                let _ = tx.send((event.event.clone(), event.data.clone()));
            }
        });
        session.send("mine", "hello").unwrap();
        wait_until(|| session.summary()["activeTurn"]["origin"] == "runtime").await;
        let summary = session.summary();
        assert_eq!(summary["queue"][0]["clientMessageId"], "mine", "{summary}");
        assert_eq!(summary["queue"][0]["state"], "delivering", "{summary}");
        wait_until(|| session.status() == Status::Idle && queue_texts(&session).is_empty()).await;
        let summary = session.summary();
        assert!(summary["failedTurn"].is_null(), "{summary}");
        let rows = conversation(&session);
        assert_eq!(
            rows.iter().filter(|row| *row == "user:hello").count(),
            1,
            "{rows:?}"
        );
        assert_eq!(
            rows.last().map(String::as_str),
            Some("assistant:hello"),
            "{rows:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&steer_log)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            vec!["hello"]
        );
        reader.abort();
        while let Ok((event, data)) = rx.try_recv() {
            assert_ne!(event, "error", "the refusal is not an error: {data}");
        }
    }

    /// #162: messages waiting when the host exits come back with the session,
    /// paused, and are sent once when the user continues.
    #[tokio::test]
    async fn waiting_messages_come_back_paused_after_a_host_restart() {
        let mut spec = RuntimeSpec::node_script(&fixture());
        spec.env
            .push(("FAKE_RUNTIME_DELAY_MS".to_string(), "60".to_string()));
        let (manager, home, workspace) = manager_with_spec(spec.clone(), 200);
        let folder = workspace.path().to_str().unwrap().to_string();
        let session = manager.create(&folder, None, None).unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("one", "first").unwrap();
        wait_until(|| session.saved_path().is_some() && session.status() == Status::Idle).await;
        session
            .send(
                "two",
                "a long message that is still being answered when the next one arrives",
            )
            .unwrap();
        wait_until(|| session.status() == Status::Running).await;
        session.send("three", "waiting").unwrap();
        session.interrupt().unwrap();
        wait_until(|| session.status() == Status::Idle).await;
        assert_eq!(
            queue_texts(&session),
            vec!["waiting"],
            "{}",
            session.summary()
        );
        let path = session.saved_path().unwrap();
        manager.shutdown();
        drop(manager);

        let restarted = Arc::new(SessionManager::new(
            Some(spec),
            home.path().to_path_buf(),
            home.path().join("data"),
            None,
            200,
            None,
        ));
        let session = restarted.create(&folder, Some(path), None).unwrap();
        wait_status(&session, Status::Idle).await;
        let summary = session.summary();
        assert_eq!(queue_texts(&session), vec!["waiting"], "{summary}");
        assert_eq!(summary["queue"][0]["clientMessageId"], "three", "{summary}");
        assert_eq!(
            summary["queue"][0]["state"], "returned",
            "nothing is sent on its own: {summary}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(queue_texts(&session), vec!["waiting"]);
        // Sending the same message again is the same message.
        assert_eq!(
            session.send("three", "waiting").unwrap()["receipt"],
            "queued"
        );
        session.continue_queue().unwrap();
        wait_until(|| queue_texts(&session).is_empty() && session.status() == Status::Idle).await;
        let rows = conversation(&session);
        assert_eq!(
            rows.iter().filter(|row| *row == "user:waiting").count(),
            1,
            "{rows:?}"
        );
        // Nothing is waiting any more, so nothing comes back the next time.
        restarted.shutdown();
        let again = crate::waiting_messages::WaitingMessages::new(Some(
            home.path().join("waiting-messages.json"),
        ));
        assert!(again
            .get(&crate::session::canonical_path(
                &session.saved_path().unwrap()
            ))
            .is_empty());
    }

    /// Stop works on a run the runtime started; what it did not use is back in
    /// the host queue, and nothing is lost or sent twice.
    #[tokio::test]
    async fn stop_during_a_run_the_runtime_started_returns_waiting_messages() {
        let prompts = tempfile::NamedTempFile::new().unwrap();
        let prompt_log = prompts.path().to_str().unwrap().to_string();
        let (manager, _home, workspace) = manager_with_env(
            200,
            &[
                ("FAKE_RUNTIME_SELF_RUN", "ready"),
                (
                    "FAKE_RUNTIME_SELF_RUN_TEXT",
                    "a long piece of flow work that takes a while to write out in full",
                ),
                ("FAKE_RUNTIME_DELAY_MS", "60"),
                ("FAKE_RUNTIME_PROMPT_LOG", &prompt_log),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_until(|| session.summary()["activeTurn"]["origin"] == "runtime").await;
        session.send("second", "two").unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        session.interrupt().unwrap();
        wait_until(|| session.status() == Status::Idle).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let summary = session.summary();
        assert!(summary["activeTurn"].is_null(), "{summary}");
        assert_eq!(queue_texts(&session), vec!["two"], "{summary}");
        assert_eq!(summary["queue"][0]["state"], "returned", "{summary}");
        session.continue_queue().unwrap();
        wait_until(|| {
            queue_texts(&session).is_empty()
                && session.status() == Status::Idle
                && std::fs::read_to_string(&prompt_log).is_ok_and(|text| text.lines().count() == 1)
        })
        .await;
        let rows = conversation(&session);
        assert_eq!(
            rows.iter().filter(|row| *row == "user:two").count(),
            1,
            "{rows:?}"
        );
    }

    /// Stop is the host's: it reports the run as stopping, ends it, and a run
    /// the runtime starts on its own right after (Flow resuming) is a run like
    /// any other: shown, given waiting messages as steers, and stoppable.
    #[tokio::test]
    async fn stop_reports_stopping_and_a_run_the_runtime_starts_after_it_is_stoppable() {
        let prompts = tempfile::NamedTempFile::new().unwrap();
        let prompt_log = prompts.path().to_str().unwrap().to_string();
        let (manager, _home, workspace) = manager_with_env(
            200,
            &[
                ("FAKE_RUNTIME_SELF_RUN", "stop"),
                (
                    "FAKE_RUNTIME_SELF_RUN_TEXT",
                    "flow picks its task list up again and keeps writing for a while",
                ),
                ("FAKE_RUNTIME_DELAY_MS", "60"),
                ("FAKE_RUNTIME_PROMPT_LOG", &prompt_log),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session
            .send("first", "a reply that is long enough to stop part way")
            .unwrap();
        wait_until(|| {
            session.summary()["activeTurn"]["phase"] == "running"
                && !conversation(&session)
                    .iter()
                    .any(|row| row.starts_with("assistant:"))
        })
        .await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        let stopped = session.interrupt().unwrap();
        assert_eq!(stopped["status"], "cancelling", "{stopped}");
        // Flow starts its own run once the stopped one settles.
        wait_until(|| session.summary()["activeTurn"]["origin"] == "runtime").await;
        let summary = session.summary();
        assert_eq!(summary["activeTurn"]["phase"], "running", "{summary}");
        assert_eq!(summary["status"], "running", "{summary}");
        let receipt = session.send("second", "two").unwrap();
        assert_eq!(receipt["waiting"], true, "{receipt}");
        let stopped = session.interrupt().unwrap();
        assert_eq!(stopped["status"], "cancelling", "{stopped}");
        assert_eq!(session.summary()["activeTurn"]["phase"], "cancelling");
        wait_until(|| session.status() == Status::Idle).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let summary = session.summary();
        assert!(summary["activeTurn"].is_null(), "{summary}");
        assert_eq!(queue_texts(&session), vec!["two"], "{summary}");
        assert_eq!(summary["queue"][0]["state"], "returned", "{summary}");
        // The session list says the host holds a message for this idle session,
        // so a client opens it live rather than from its file.
        let info = session.info();
        assert_eq!(info["queued"], 1, "{info}");
        assert_eq!(info["status"], "idle", "{info}");
        assert_eq!(session.interrupt().unwrap()["status"], "idle");
        session.continue_queue().unwrap();
        wait_until(|| {
            queue_texts(&session).is_empty()
                && session.status() == Status::Idle
                && std::fs::read_to_string(&prompt_log).is_ok_and(|text| text.lines().count() == 2)
        })
        .await;
        let rows = conversation(&session);
        assert_eq!(
            rows.iter().filter(|row| *row == "user:two").count(),
            1,
            "{rows:?}"
        );
    }

    /// Stop while the prompt is still in the runtime's input handlers, where an
    /// abort finds no run: the host stops the run when it starts.
    #[tokio::test]
    async fn stop_before_the_runtime_starts_the_run_stops_it_when_it_starts() {
        let (manager, _home, workspace) = manager_with_env(
            200,
            &[
                ("FAKE_RUNTIME_INPUT_DELAY_MS", "300"),
                ("FAKE_RUNTIME_DELAY_MS", "60"),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session
            .send("first", "a reply that would take a good while to write out")
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let stopped = session.interrupt().unwrap();
        assert_eq!(stopped["status"], "cancelling", "{stopped}");
        let summary = session.summary();
        assert_eq!(summary["activeTurn"]["phase"], "cancelling", "{summary}");
        assert_eq!(summary["status"], "running", "{summary}");
        wait_until(|| session.status() == Status::Idle).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(session.summary()["activeTurn"].is_null());
        let rows = conversation(&session);
        assert!(
            !rows
                .iter()
                .any(|row| row == "assistant:a reply that would take a good while to write out"),
            "the run was stopped, not answered in full: {rows:?}"
        );
    }

    /// A prompt the runtime answers "started" whose run ends before the agent
    /// starts (no `agent_start`): the settle still ends the run.
    #[tokio::test]
    async fn a_run_that_settles_without_starting_ends() {
        let (manager, _home, workspace) = manager_with_env(200, &[]);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("first", "NOSTART one").unwrap();
        wait_until(|| {
            session.status() == Status::Idle && session.summary()["activeTurn"].is_null()
        })
        .await;
        session.send("second", "two").unwrap();
        wait_until(|| {
            session.status() == Status::Idle
                && conversation(&session).last().map(String::as_str) == Some("assistant:two")
        })
        .await;
    }

    /// A prompt displaced by a run the runtime started, which the runtime then
    /// starts after all (its own run ended while the prompt waited in the input
    /// handlers): it becomes the run, with its row once in history.
    #[tokio::test]
    async fn a_displaced_prompt_the_runtime_starts_later_becomes_the_run() {
        let steers = tempfile::NamedTempFile::new().unwrap();
        let steer_log = steers.path().to_str().unwrap().to_string();
        let (manager, _home, workspace) = manager_with_env(
            200,
            &[
                ("FAKE_RUNTIME_SELF_RUN", "prompt"),
                ("FAKE_RUNTIME_SELF_RUN_TEXT", "ok"),
                ("FAKE_RUNTIME_INPUT_DELAY_MS", "500"),
                ("FAKE_RUNTIME_DELAY_MS", "15"),
                ("FAKE_RUNTIME_STEER_LOG", &steer_log),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("mine", "hello").unwrap();
        // The runtime's own run displaces the prompt for 500 ms: it waits as "delivering".
        wait_until(|| session.summary()["queue"][0]["state"] == "delivering").await;
        // The prompt's own run is short (a few 15 ms steps), too short to catch
        // by polling on a loaded machine. Wait for its outcome instead: it was
        // the run's own message, after the runtime's reply, then answered.
        wait_until(|| {
            session.status() == Status::Idle
                && conversation(&session) == vec!["assistant:ok", "user:hello", "assistant:hello"]
        })
        .await;
        let summary = session.summary();
        assert!(
            summary["failedTurn"].is_null()
                && summary["queue"].as_array().is_some_and(Vec::is_empty),
            "{summary}"
        );

        assert_eq!(
            std::fs::read_to_string(&steer_log).unwrap_or_default(),
            "",
            "never steered"
        );
    }

    /// Removing a message the runtime has as a prompt it has not answered: it
    /// cannot be taken back, so the host drops it when the runtime answers.
    #[tokio::test]
    async fn removing_a_displaced_prompt_drops_it_when_the_runtime_answers() {
        let steers = tempfile::NamedTempFile::new().unwrap();
        let steer_log = steers.path().to_str().unwrap().to_string();
        let (manager, _home, workspace) = manager_with_env(
            200,
            &[
                ("FAKE_RUNTIME_SELF_RUN", "prompt"),
                (
                    "FAKE_RUNTIME_SELF_RUN_TEXT",
                    "flow work that was already scheduled",
                ),
                ("FAKE_RUNTIME_INPUT_DELAY_MS", "300"),
                ("FAKE_RUNTIME_DELAY_MS", "40"),
                ("FAKE_RUNTIME_STEER_LOG", &steer_log),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("mine", "hello").unwrap();
        wait_until(|| session.summary()["queue"][0]["state"] == "delivering").await;
        assert_eq!(
            session.cancel_message("mine").unwrap()["status"],
            "cancelling"
        );
        wait_until(|| session.status() == Status::Idle && queue_texts(&session).is_empty()).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let rows = conversation(&session);
        assert!(!rows.iter().any(|row| row == "user:hello"), "{rows:?}");
        assert_eq!(
            std::fs::read_to_string(&steer_log).unwrap_or_default(),
            "",
            "never steered"
        );
        assert!(session.summary()["activeTurn"].is_null());
    }

    #[tokio::test]
    async fn a_removed_message_never_reaches_the_runtime() {
        let prompts = tempfile::NamedTempFile::new().unwrap();
        let prompt_log = prompts.path().to_str().unwrap().to_string();
        let (manager, _home, workspace) = manager_with_env(
            200,
            &[
                ("FAKE_RUNTIME_STEPS", "2"),
                ("FAKE_RUNTIME_HANG_TOOL", "1"),
                ("FAKE_RUNTIME_PROMPT_LOG", &prompt_log),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("first", "one").unwrap();
        wait_until(|| {
            session.history(50, None)["messages"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["kind"] == "assistant"))
        })
        .await;
        session.send("second", "two").unwrap();
        session.send("third", "three").unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            session.cancel_message("second").unwrap()["status"],
            "cancelled"
        );
        assert_eq!(queue_texts(&session), vec!["three"]);
        tokio::time::sleep(Duration::from_millis(200)).await;
        session.interrupt().unwrap();
        wait_until(|| session.status() == Status::Idle).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        session.continue_queue().unwrap();
        wait_until(|| {
            queue_texts(&session).is_empty()
                && std::fs::read_to_string(&prompt_log).is_ok_and(|text| text.lines().count() == 2)
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let rows = conversation(&session);
        assert!(!rows.contains(&"user:two".to_string()), "{rows:?}");
        assert_eq!(
            rows.iter().filter(|row| *row == "user:three").count(),
            1,
            "{rows:?}"
        );
        let sent = std::fs::read_to_string(&prompt_log).unwrap();
        assert_eq!(
            sent.lines().collect::<Vec<_>>(),
            vec!["one", "three"],
            "{sent}"
        );
    }

    #[tokio::test]
    async fn a_message_the_runtime_will_not_steer_runs_as_the_next_turn() {
        let prompts = tempfile::NamedTempFile::new().unwrap();
        let prompt_log = prompts.path().to_str().unwrap().to_string();
        let (manager, _home, workspace) = manager_with_env(
            200,
            &[
                ("FAKE_RUNTIME_STEPS", "2"),
                ("FAKE_RUNTIME_DELAY_MS", "60"),
                ("FAKE_RUNTIME_PROMPT_LOG", &prompt_log),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let mut rx = session.subscribe();
        session.send("first", "one").unwrap();
        wait_until(|| {
            session.history(50, None)["messages"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["kind"] == "assistant"))
        })
        .await;
        session.send("second", "/ext run").unwrap();
        wait_until(|| {
            std::fs::read_to_string(&prompt_log).is_ok_and(|text| text.lines().count() == 2)
        })
        .await;
        wait_until(|| session.status() == Status::Idle && queue_texts(&session).is_empty()).await;
        let sent = std::fs::read_to_string(&prompt_log).unwrap();
        assert_eq!(
            sent.lines().collect::<Vec<_>>(),
            vec!["one", "/ext run"],
            "{sent}"
        );
        // The refusal is the host's to handle; nobody sees a runtime error for it.
        while let Ok(event) = rx.try_recv() {
            assert_ne!(event.event, "error", "{:?}", event.data);
        }
    }

    #[tokio::test]
    async fn a_message_flow_holds_waits_visibly_and_runs_once_when_released() {
        let prompts = tempfile::NamedTempFile::new().unwrap();
        let prompt_log = prompts.path().to_str().unwrap().to_string();
        let (manager, _home, workspace) = manager_with_env(
            200,
            &[
                ("FAKE_RUNTIME_STEPS", "2"),
                ("FAKE_RUNTIME_DELAY_MS", "80"),
                ("FAKE_RUNTIME_PROMPT_LOG", &prompt_log),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("first", "one").unwrap();
        wait_until(|| {
            session.history(50, None)["messages"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["kind"] == "assistant"))
        })
        .await;
        session.send("second", "HOLD me").unwrap();
        // Taken by the extension, not delivered: still waiting, shown as held, not in history.
        wait_until(|| session.summary()["queue"][0]["state"] == "held").await;
        assert!(
            session.cancel_message("second").is_err(),
            "a held message cannot be removed here"
        );
        let users = |session: &crate::session::Session| -> Vec<String> {
            conversation(session)
                .into_iter()
                .filter_map(|row| row.strip_prefix("user:").map(str::to_string))
                .collect()
        };
        assert_eq!(users(&session), vec!["one"]);
        // Released after the run ended: the host runs it as the next turn, once.
        wait_until(|| {
            std::fs::read_to_string(&prompt_log).is_ok_and(|text| text.lines().count() == 2)
        })
        .await;
        wait_until(|| session.status() == Status::Idle && queue_texts(&session).is_empty()).await;
        let sent = std::fs::read_to_string(&prompt_log).unwrap();
        assert_eq!(
            sent.lines().collect::<Vec<_>>(),
            vec!["one", "HOLD me"],
            "{sent}"
        );
        assert_eq!(users(&session), vec!["one", "HOLD me"]);
    }

    #[tokio::test]
    async fn a_steered_message_keeps_its_images() {
        let (manager, _home, workspace) = manager_with_env(
            200,
            &[("FAKE_RUNTIME_STEPS", "3"), ("FAKE_RUNTIME_DELAY_MS", "60")],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("first", "one").unwrap();
        wait_until(|| {
            session.history(50, None)["messages"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["kind"] == "assistant"))
        })
        .await;
        session
            .send_with_client(
                "second",
                "look",
                None,
                &[Attachment {
                    name: "pixel.png".into(),
                    mime_type: "image/png".into(),
                    data: "AAEC".into(),
                }],
            )
            .unwrap();
        assert_eq!(session.summary()["queue"][0]["images"], 1);
        wait_until(|| session.status() == Status::Idle && queue_texts(&session).is_empty()).await;
        let history = session.history(50, None);
        let user = history["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "user" && row["text"] == "look")
            .cloned()
            .unwrap();
        assert_eq!(user["attachments"][0]["mimeType"], "image/png", "{user}");
        let messages = session
            .request(json!({ "type": "get_messages" }), Duration::from_secs(2))
            .await
            .unwrap();
        let delivered = messages.get("data").unwrap_or(&messages)["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "user" && message["content"][0]["text"] == "look")
            .cloned()
            .unwrap();
        assert_eq!(
            delivered["content"][1]["mimeType"], "image/png",
            "{delivered}"
        );
    }

    #[tokio::test]
    async fn a_handled_prompt_ends_the_turn_without_a_run() {
        let (manager, _home, workspace) = manager_with_env(50, &[("FAKE_RUNTIME_HANDLED", "1")]);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("kept-by-flow", "hello").unwrap();
        session.send("kept-again", "next").unwrap();
        // Before the fix the host stayed Running forever after a handled prompt.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(session.status(), Status::Idle);
        let users = session.history(50, None)["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["kind"] == "user")
            .count();
        // Not in the transcript yet: the runtime has not used them.
        assert_eq!(users, 0, "{}", session.history(50, None));
        // Neither is left without a state: each is a waiting message the
        // extension holds (the runtime gives no reason, so none is shown).
        let summary = session.summary();
        let states: Vec<&str> = summary["queue"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["state"].as_str())
            .collect();
        assert_eq!(states, ["held", "held"], "{summary}");
    }

    #[tokio::test]
    async fn repeated_crashes_end_in_error() {
        let (manager, _home, workspace) =
            manager_with_env(50, &[("FAKE_RUNTIME_EXIT_ON_START_MS", "5")]);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        // A window shows it (a session nobody uses waits for its next message).
        let _stream = manager.connect_client("window");
        manager.hold("window", &session.id);
        wait_until(|| session.status() == Status::Error).await;
        assert_eq!(session.status(), Status::Error);
    }

    /// A saved conversation opened while its runtime is not up: a message sent
    /// now waits for the runtime to report the session's model.
    async fn failing_session(
        env: &[(&str, &str)],
    ) -> (
        Arc<crate::session::Session>,
        Arc<SessionManager>,
        tempfile::TempDir,
        tempfile::TempDir,
        String,
    ) {
        let (manager, home, workspace) = manager_with_env(50, env);
        let header = json!({ "type": "session", "version": 3, "id": "fails", "timestamp": "2026-01-01T00:00:00Z", "cwd": workspace.path().to_string_lossy() });
        let file = workspace.path().join("fails.jsonl");
        std::fs::write(&file, format!("{header}\n")).unwrap();
        let path = file.to_string_lossy().into_owned();
        let session = manager
            .create(workspace.path().to_str().unwrap(), Some(path.clone()), None)
            .unwrap();
        session.send("waiting", "hello").unwrap();
        (session, manager, home, workspace, path)
    }

    /// What a client is left with once the session has failed: no turn to
    /// wait for, no runtime to stop, and the reason.
    fn assert_failed_and_settled(session: &crate::session::Session, code: &str) {
        let summary = session.summary();
        assert_eq!(summary["status"], "error", "{summary}");
        assert!(
            summary["activeTurn"].is_null(),
            "a failed session keeps no turn waiting: {summary}"
        );
        assert_eq!(
            session.runtime_pid(),
            None,
            "a failed session keeps no runtime"
        );
        // The one session-level error is the snapshot's `failure`, never also an event.
        assert_eq!(summary["failure"]["code"], code, "{summary}");
        assert_eq!(summary["failure"]["recovery"], "restart", "{summary}");
        let (events, _) = session.events_after(1);
        assert!(
            events.iter().all(|event| event.event != "error"),
            "a failure is not reported twice"
        );
        // Stop has nothing left to wait for (it used to answer "cancelling" or
        // leave "Stopping…" up forever).
        let stop = session.cancel_message("waiting").unwrap();
        assert_ne!(stop["status"], "cancelling", "{stop}");
    }

    #[tokio::test]
    async fn a_session_the_runtime_refuses_to_open_fails_at_once_and_ends_the_waiting_turn() {
        let starts = tempfile::NamedTempFile::new().unwrap();
        let starts_path = starts.path().to_string_lossy().into_owned();
        let (session, manager, _home, _workspace, path) = failing_session(&[
            (
                "FAKE_RUNTIME_SWITCH_ERROR",
                "Flow session metadata is missing or inconsistent.",
            ),
            ("FAKE_RUNTIME_START_LOG", &starts_path),
        ])
        .await;
        wait_until(|| session.status() == Status::Error).await;
        assert_failed_and_settled(&session, "session-attach-failed");
        // The runtime's own words, unwrapped: the client localizes from the code.
        let summary = session.summary();
        assert_eq!(
            summary["failure"]["text"], "Flow session metadata is missing or inconsistent.",
            "{summary}"
        );
        // The refusal is about the file, not the runtime: no restart may follow.
        tokio::time::sleep(Duration::from_millis(600)).await;
        let started = std::fs::read_to_string(starts.path())
            .unwrap()
            .lines()
            .count();
        assert_eq!(
            started, 1,
            "a refused session is not retried on new runtimes"
        );
        assert_eq!(session.status(), Status::Error);
        // Opening it again is a new attempt with a new session.
        let again = manager
            .create(_workspace.path().to_str().unwrap(), Some(path), None)
            .unwrap();
        assert!(!Arc::ptr_eq(&again, &session));
        manager.stop_all();
    }

    /// Restart after a crash opens the conversation again as a new session. The
    /// message that got no reply is only known to the host, so the new session
    /// keeps it, with its Retry, instead of showing it as if nothing happened.
    #[tokio::test]
    async fn a_restarted_conversation_keeps_the_message_that_got_no_reply() {
        let (manager, _home, workspace) =
            manager_with_env(50, &[("FAKE_RUNTIME_CRASH_ON_PROMPT", "1")]);
        let header = json!({ "type": "session", "version": 3, "id": "crashes", "timestamp": "2026-01-01T00:00:00Z", "cwd": workspace.path().to_string_lossy() });
        let file = workspace.path().join("crashes.jsonl");
        std::fs::write(&file, format!("{header}\n")).unwrap();
        let path = file.to_string_lossy().into_owned();
        let session = manager
            .create(workspace.path().to_str().unwrap(), Some(path.clone()), None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("lost", "hello").unwrap();
        wait_until(|| !session.summary()["failedTurn"].is_null()).await;
        let failed = session.summary()["failedTurn"].clone();
        assert_eq!(failed["clientMessageId"], "lost", "{failed}");
        // What Restart session does after the host gave up: open the file again.
        session.stop();
        let again = manager
            .create(workspace.path().to_str().unwrap(), Some(path), None)
            .unwrap();
        assert!(!Arc::ptr_eq(&again, &session));
        assert_eq!(again.summary()["failedTurn"], failed, "{}", again.summary());
        manager.stop_all();
    }

    /// #173: a process keeps the environment it was started with. After the
    /// saved environment changes, an open idle session runs in a new runtime
    /// with the new values, on the same session file; a change that is not to
    /// the environment keeps its runtime.
    /// Saved variables live in the Windows protected store, so this runs on Windows.
    #[cfg(windows)]
    #[tokio::test]
    async fn an_environment_change_gives_an_open_session_a_runtime_with_the_new_values() {
        let starts = tempfile::NamedTempFile::new().unwrap();
        let starts_path = starts.path().to_string_lossy().into_owned();
        let (manager, _home, workspace) = manager_with_env(
            50,
            &[
                ("FAKE_RUNTIME_START_LOG", &starts_path),
                ("FAKE_RUNTIME_LOG_VAR", "JOUZU_TEST_SAVED"),
            ],
        );
        let save = |value: &str, enabled: bool| {
            crate::environment::save(
                manager.runtime_home(),
                &[crate::environment::Entry {
                    name: "JOUZU_TEST_SAVED".into(),
                    value: value.into(),
                    enabled,
                }],
            )
            .unwrap();
        };
        save("before", true);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        let _stream = manager.connect_client("window");
        manager.hold("window", &session.id);
        wait_status(&session, Status::Idle).await;
        let first = session.runtime_pid().unwrap();
        let file = session.summary()["sessionFile"].clone();

        // Not an environment change: the runtime re-reads its files and stays.
        manager.reload_configuration();
        tokio::time::sleep(Duration::from_millis(800)).await;
        wait_status(&session, Status::Idle).await;
        assert_eq!(
            session.runtime_pid(),
            Some(first),
            "a reload without an environment change keeps the runtime"
        );

        save("after", true);
        manager.reload_configuration();
        wait_until(|| {
            session.status() == Status::Idle
                && session.runtime_pid().is_some_and(|pid| pid != first)
        })
        .await;
        let lines: Vec<String> = std::fs::read_to_string(starts.path())
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert!(
            lines.first().is_some_and(|line| line.ends_with(" before")),
            "{lines:?}"
        );
        assert!(
            lines.last().is_some_and(|line| line.ends_with(" after")),
            "{lines:?}"
        );
        assert_eq!(
            session.summary()["sessionFile"],
            file,
            "the same conversation continues"
        );
        assert!(
            session.summary()["failure"].is_null(),
            "{}",
            session.summary()
        );

        // Turned off: the next runtime no longer receives it.
        let second = session.runtime_pid().unwrap();
        save("after", false);
        manager.reload_configuration();
        wait_until(|| {
            session.status() == Status::Idle
                && session.runtime_pid().is_some_and(|pid| pid != second)
        })
        .await;
        let last = std::fs::read_to_string(starts.path())
            .unwrap()
            .lines()
            .last()
            .unwrap()
            .to_string();
        assert!(!last.contains("after"), "{last}");
        // A message still gets its answer.
        session.send("after-restart", "hello").unwrap();
        wait_until(|| {
            session.status() == Status::Idle && session.summary()["activeTurn"].is_null()
        })
        .await;
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_runtime_that_keeps_dying_while_starting_fails_the_session() {
        let (session, manager, _home, _workspace, _path) = failing_session(&[
            ("FAKE_RUNTIME_IGNORE_STDIN", "1"),
            ("FAKE_RUNTIME_EXIT_ON_START_MS", "5"),
        ])
        .await;
        for _ in 0..200 {
            if session.status() == Status::Error {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_failed_and_settled(&session, "runtime-crashed");
        manager.stop_all();
    }

    #[tokio::test]
    async fn persisted_session_ids_are_stable_and_distinct() {
        let workspace = tempfile::tempdir().unwrap();
        let first = workspace.path().join("first.jsonl");
        let second = workspace.path().join("second.jsonl");
        std::fs::write(&first, "{}\n").unwrap();
        std::fs::write(&second, "{}\n").unwrap();
        let first_id = crate::session::session_id_for_path(first.to_str().unwrap());
        let again = crate::session::session_id_for_path(first.to_str().unwrap());
        let other = crate::session::session_id_for_path(second.to_str().unwrap());
        assert_eq!(first_id, again);
        assert_ne!(first_id, other);
    }

    #[tokio::test]
    async fn garbage_output_is_counted_not_silent() {
        let (manager, _home, workspace) = manager_with_env(50, &[("FAKE_RUNTIME_GARBAGE", "1")]);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        wait_until(|| session.runtime_parse_errors() > 0).await;
        assert!(session.runtime_parse_errors() > 0);
    }

    #[tokio::test]
    async fn get_state_is_answered_while_streaming() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("client-1", "hello").unwrap();
        let state = session
            .request(json!({ "type": "get_state" }), Duration::from_secs(1))
            .await
            .expect("get_state during streaming");
        assert_eq!(state["model"]["id"], "model");
    }

    #[tokio::test]
    async fn a_hung_runtime_does_not_block_health_or_list() {
        let (manager, _home, workspace) =
            manager_with_env(50, &[("FAKE_RUNTIME_IGNORE_STDIN", "1")]);
        let manager_for_app = manager.clone();
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        let app = app(manager_for_app);

        let started = Instant::now();
        let health = call(
            app.clone(),
            request(Method::GET, "/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(health.0, StatusCode::OK, "{}", health.2);
        assert!(started.elapsed() < Duration::from_millis(250));

        let started = Instant::now();
        let list = call(
            app,
            request(Method::GET, "/v1/sessions")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(list.0, StatusCode::OK, "{}", list.2);
        assert!(started.elapsed() < Duration::from_millis(250));

        wait_until(|| matches!(session.status(), Status::Recovering | Status::Error)).await;
    }

    #[tokio::test]
    async fn stopping_a_pending_session_cancels_it_without_a_runtime() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        assert_eq!(session.status(), Status::Pending);
        session.stop();
        assert_eq!(session.status(), Status::Cancelled);
        assert!(session.runtime_pid().is_none());
        assert!(manager.list().is_empty());
    }

    /// The stored identity is a path other programs accept: a verbatim disk
    /// path loses its prefix, and a verbatim network path keeps its `\\`
    /// rather than turning into `UNC\...`.
    #[test]
    fn a_verbatim_path_loses_only_the_verbatim_prefix() {
        assert_eq!(crate::session::canonical_path(r"\\?\C:\work"), r"C:\work");
        assert_eq!(
            crate::session::canonical_path(r"\\?\UNC\server\share\work"),
            r"\\server\share\work"
        );
    }

    #[tokio::test]
    async fn a_workspace_is_listed_by_its_real_path() {
        let (manager, home, workspace) = manager(50);
        let real = workspace.path().join("real");
        std::fs::create_dir_all(real.join("nested")).unwrap();
        // A saved list keeps the tests from creating the user's default
        // workspace just to make the list non-empty.
        let other = workspace.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        let seed = json!([{
            "id": "seed",
            "path": other.to_string_lossy(),
            "environment": { "kind": "windows" },
        }]);
        std::fs::write(home.path().join("recent.json"), seed.to_string()).unwrap();
        let roundabout = real.join("nested").join("..");
        let added = manager
            .add_workspaces(&[roundabout.to_string_lossy().into_owned()])
            .unwrap();
        let expected = crate::session::workspace_text(&real).unwrap();
        let matching = added
            .iter()
            .filter(|value| value["path"] == json!(expected))
            .count();
        assert_eq!(matching, 1, "{added:?}");
        let listed = manager.workspaces();
        let matching = listed
            .iter()
            .filter(|value| value["path"] == json!(expected))
            .count();
        assert_eq!(matching, 1, "{listed:?}");
    }

    /// #239: on macOS a home under `/var` reaches the same folder as its real
    /// `/private/var` path. A file written before this fix holds both spellings,
    /// and both reaching the same folder must list as one workspace.
    #[cfg(unix)]
    #[tokio::test]
    async fn one_folder_through_a_link_is_one_workspace() {
        use std::os::unix::fs::symlink;

        let (manager, home, workspace) = manager(50);
        let real = workspace.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = workspace.path().join("link");
        symlink(&real, &link).unwrap();
        let expected = crate::session::workspace_text(&real).unwrap();
        // A saved list keeps the test from creating the user's default
        // workspace just to make the list non-empty.
        let other = workspace.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        let seed = json!([{
            "id": "seed",
            "path": other.to_string_lossy(),
            "environment": { "kind": "windows" },
        }]);
        std::fs::write(home.path().join("recent.json"), seed.to_string()).unwrap();

        let added = manager
            .add_workspaces(&[
                link.to_string_lossy().into_owned(),
                real.to_string_lossy().into_owned(),
            ])
            .unwrap();
        let matching = added
            .iter()
            .filter(|value| value["path"] == json!(expected))
            .count();
        assert_eq!(matching, 1, "{added:?}");

        let older = json!([
            { "id": format!("windows:{}", link.display()), "path": link.to_string_lossy(), "environment": { "kind": "windows" } },
            { "id": format!("windows:{}", real.display()), "path": real.to_string_lossy(), "environment": { "kind": "windows" } },
        ]);
        std::fs::write(home.path().join("recent.json"), older.to_string()).unwrap();
        let listed = manager.workspaces();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0]["path"], json!(expected), "{listed:?}");
    }

    #[tokio::test]
    async fn new_sessions_in_one_workspace_are_distinct() {
        let (manager, _home, workspace) = manager(50);
        let first = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        let second = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        assert_ne!(first.id, second.id);
    }

    #[tokio::test]
    async fn a_new_session_starts_its_runtime_and_sends_once_it_has_a_model() {
        let (manager, _home, workspace) = manager(50);
        let app = app(manager.clone());
        let body = json!({ "workspacePath": workspace.path() });
        let response = call(
            app.clone(),
            request(Method::POST, "/v1/sessions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await;
        assert_eq!(response.0, StatusCode::ACCEPTED, "{}", response.2);
        let value: Value = serde_json::from_str(&response.2).unwrap();
        // Its runtime starts at once; until it answers, the model is resolving.
        assert_eq!(value["status"], "starting");
        assert_eq!(value["model"], json!({ "state": "resolving" }));
        let session_id = value["sessionId"].as_str().unwrap().to_string();
        let session = manager.get(&session_id).unwrap();
        wait_status(&session, Status::Idle).await;
        assert!(session.runtime_pid().is_some());
        assert_eq!(session.summary()["model"]["state"], "ready");

        let send = call(
            app,
            request(Method::POST, &format!("/v1/sessions/{session_id}/messages"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "clientMessageId": "pending-1", "text": "hello" }).to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(send.0, StatusCode::ACCEPTED, "{}", send.2);
        wait_status(&session, Status::Idle).await;
    }

    #[tokio::test]
    async fn a_saved_session_whose_last_line_was_cut_off_is_still_listed() {
        let (manager, _home, workspace) = manager(50);
        let directory = manager.runtime_home().join("state").join("sessions");
        std::fs::create_dir_all(&directory).unwrap();
        let cwd = workspace.path().to_string_lossy().replace('\\', "/");
        std::fs::write(
            directory.join("cut.jsonl"),
            format!("{{\"type\":\"session\",\"cwd\":\"{cwd}\"}}\n{{\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n{{\"type\":\"message\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"cut of"),
        )
        .unwrap();
        let listed = manager.persisted(None, true);
        assert!(
            listed.iter().any(|entry| entry["sessionPath"]
                .as_str()
                .is_some_and(|path| path.ends_with("cut.jsonl"))),
            "{listed:?}"
        );
    }

    /// A saved session whose folder was deleted (#174) stays in its own folder:
    /// the list says the folder is missing, its history can be read, and opening
    /// it is refused instead of starting a runtime in the folder the client shows.
    #[tokio::test]
    async fn a_saved_session_whose_folder_is_gone_is_refused_and_keeps_its_folder() {
        let (manager, _home, workspace) = manager(50);
        let gone = tempfile::tempdir().unwrap();
        let folder = gone.path().join("ui-test");
        std::fs::create_dir_all(&folder).unwrap();
        let directory = manager.runtime_home().join("state").join("sessions");
        std::fs::create_dir_all(&directory).unwrap();
        let header = json!({ "type": "session", "version": 3, "id": "gone", "timestamp": "2026-01-01T00:00:00Z", "cwd": folder.to_string_lossy() });
        let user =
            json!({ "type": "message", "message": { "role": "user", "content": "remember this" } });
        let file = directory.join("gone.jsonl");
        std::fs::write(&file, format!("{header}\n{user}\n")).unwrap();
        let app = app(manager.clone());
        let listed: Value = serde_json::from_str(
            &call(
                app.clone(),
                request(Method::GET, "/v1/sessions/persisted")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .2,
        )
        .unwrap();
        assert_eq!(listed["sessions"][0]["folderMissing"], false, "{listed}");

        std::fs::remove_dir_all(&folder).unwrap();
        // Read from the cached index: the folder is checked when listed.
        let listed: Value = serde_json::from_str(
            &call(
                app.clone(),
                request(Method::GET, "/v1/sessions/persisted")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .2,
        )
        .unwrap();
        let entry = &listed["sessions"][0];
        assert_eq!(entry["folderMissing"], true, "{listed}");
        assert_eq!(
            entry["workspacePath"],
            json!(crate::session::canonical_path(&folder.to_string_lossy())),
            "{listed}"
        );

        let opened = call(
            app.clone(),
            request(Method::POST, "/v1/sessions")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "workspacePath": workspace.path(), "sessionPath": file, "clientId": "window" }).to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(opened.0, StatusCode::CONFLICT, "{}", opened.2);
        assert!(opened.2.contains("session-folder-missing"), "{}", opened.2);
        // Nothing was started for it, in any folder.
        let live: Value = serde_json::from_str(
            &call(
                app.clone(),
                request(Method::GET, "/v1/sessions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .2,
        )
        .unwrap();
        assert_eq!(live["sessions"].as_array().map(Vec::len), Some(0), "{live}");
        // Its history is still there to read.
        let query = format!(
            "/v1/sessions/history?sessionPath={}",
            urlencoding_path(&file)
        );
        let history = call(
            app,
            request(Method::GET, &query).body(Body::empty()).unwrap(),
        )
        .await;
        assert!(history.2.contains("remember this"), "{}", history.2);
        manager.stop_all();
    }

    fn urlencoding_path(path: &std::path::Path) -> String {
        path.to_string_lossy()
            .bytes()
            .map(|byte| match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (byte as char).to_string()
                }
                other => format!("%{other:02X}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn persisted_list_is_cached_until_refresh() {
        let (manager, _home, workspace) = manager(50);
        let directory = manager.runtime_home().join("state").join("sessions");
        std::fs::create_dir_all(&directory).unwrap();
        let cwd = workspace.path().to_string_lossy().replace('\\', "/");
        let first = directory.join("first.jsonl");
        std::fs::write(
            &first,
            format!("{{\"type\":\"session\",\"cwd\":\"{cwd}\"}}\n{{\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n"),
        )
        .unwrap();
        let app = app(manager);
        let listed = call(
            app.clone(),
            request(Method::GET, "/v1/sessions/persisted")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert!(listed.2.contains("first.jsonl"), "{}", listed.2);

        let second = directory.join("second.jsonl");
        std::fs::write(
            &second,
            format!("{{\"type\":\"session\",\"cwd\":\"{cwd}\"}}\n{{\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n"),
        )
        .unwrap();
        let cached = call(
            app.clone(),
            request(Method::GET, "/v1/sessions/persisted")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert!(!cached.2.contains("second.jsonl"), "{}", cached.2);

        let refreshed = call(
            app,
            request(Method::GET, "/v1/sessions/persisted?refresh=1")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert!(refreshed.2.contains("second.jsonl"), "{}", refreshed.2);
    }

    // #67: with no tools.json the Tools page still gets a full image section.
    #[tokio::test]
    async fn tools_read_fills_defaults_when_the_file_is_missing_or_partial() {
        let (manager, home, _workspace) = manager(50);
        let app = app(manager);
        let missing = call(
            app.clone(),
            request(Method::GET, "/v1/tools")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(missing.0, StatusCode::OK, "{}", missing.2);
        let body: Value = serde_json::from_str(&missing.2).unwrap();
        // No image report for this configuration yet.
        assert_eq!(body["state"], "checking");
        assert_eq!(body["report"], Value::Null);
        assert_eq!(
            body["settings"],
            json!({ "image": { "enabled": true, "provider": "", "model": "", "size": "1K", "maxImages": 3 }, "reviewTools": ["generate_image"] })
        );

        let agent = home.path().join("data").join("agent");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(
            agent.join("tools.json"),
            json!({ "image": { "enabled": false, "model": "bad model!", "size": "9K", "maxImages": 50 } })
                .to_string(),
        )
        .unwrap();
        let partial = call(
            app,
            request(Method::GET, "/v1/tools")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let body: Value = serde_json::from_str(&partial.2).unwrap();
        assert_eq!(
            body["settings"],
            json!({ "image": { "enabled": false, "provider": "", "model": "", "size": "1K", "maxImages": 10 }, "reviewTools": ["generate_image"] })
        );
    }

    /// "Mark commits made by the agent" is off until saved on, in a file of its
    /// own beside tools.json.
    #[tokio::test]
    async fn attribution_is_off_until_saved_on() {
        let (manager, home, _workspace) = manager(50);
        let app = app(manager);
        let get = || {
            request(Method::GET, "/v1/attribution")
                .body(Body::empty())
                .unwrap()
        };
        let put = |body: Value| {
            request(Method::PUT, "/v1/attribution")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let both = |enabled: bool, author: bool| {
            json!({ "enabled": enabled, "author": author }).to_string()
        };
        let fresh = call(app.clone(), get()).await;
        assert_eq!(fresh.2, both(false, false));
        let refused = call(app.clone(), put(json!({ "enabled": "yes" }))).await;
        assert_eq!(refused.0, StatusCode::BAD_REQUEST, "{}", refused.2);
        let empty = call(app.clone(), put(json!({}))).await;
        assert_eq!(empty.0, StatusCode::BAD_REQUEST, "{}", empty.2);
        let on = call(app.clone(), put(json!({ "enabled": true }))).await;
        assert_eq!(on.0, StatusCode::OK, "{}", on.2);
        let file = || -> Value {
            serde_json::from_str(
                &std::fs::read_to_string(
                    home.path()
                        .join("data")
                        .join("agent")
                        .join("attribution.json"),
                )
                .unwrap(),
            )
            .unwrap()
        };
        assert_eq!(file(), json!({ "enabled": true, "author": false }));
        // "Commit as Jouzu Desktop" is saved on its own and survives marking going off and on.
        assert_eq!(
            call(app.clone(), put(json!({ "author": true }))).await.2,
            both(true, true)
        );
        assert_eq!(
            call(app.clone(), put(json!({ "enabled": false }))).await.2,
            both(false, true)
        );
        assert_eq!(file(), json!({ "enabled": false, "author": true }));
        assert_eq!(
            call(
                app.clone(),
                put(json!({ "enabled": true, "author": false }))
            )
            .await
            .2,
            both(true, false)
        );
        assert_eq!(call(app, get()).await.2, both(true, false));
    }

    /// A configuration change raises the generation, shows the models as
    /// updating and the tools as checking, and publishes again once the new
    /// runtimes answered: the list, and the image report for that generation.
    #[tokio::test]
    async fn a_configuration_change_is_published_with_its_answers() {
        let prompts = tempfile::NamedTempFile::new().unwrap();
        let log = prompts.path().to_string_lossy().into_owned();
        let (manager, _home, _workspace) = manager_with_env(
            50,
            &[
                ("FAKE_IMAGE_USABLE", "1"),
                ("FAKE_RUNTIME_PROMPT_LOG", log.as_str()),
            ],
        );
        let hub = events::EventHub::new();
        let home = std::env::temp_dir();
        let control = Arc::new(
            control::ControlManager::new(&home, &home, None, &home.join("data"), Some(hub.clone()))
                .expect("control manager"),
        );
        connect_app_view(&control, &manager);
        let pool = manager.enable_warm_runtime().expect("warm pool");
        let ready = || {
            let view = control.view();
            view["models"]["state"] == "ready" && view["tools"]["state"] == "ready"
        };
        wait_until(ready).await;
        let first = control.view();
        assert_eq!(first["configGeneration"], 0, "{first}");
        assert_eq!(first["models"]["generation"], 0, "{first}");
        assert!(
            !first["models"]["list"].as_array().unwrap().is_empty(),
            "{first}"
        );
        assert_eq!(first["tools"]["report"]["usable"], true, "{first}");

        // A sign-in, a sign-out or a saved key: the host's on_change.
        let mut events = hub.subscribe();
        recycle_warm_runtime(&manager);
        control.notify();
        let changed = control.view();
        assert_eq!(changed["configGeneration"], 1, "{changed}");
        assert_eq!(changed["models"]["state"], "updating", "{changed}");
        assert_eq!(changed["tools"]["state"], "checking", "{changed}");
        wait_until(ready).await;
        let after = control.view();
        assert_eq!(after["models"]["generation"], 1, "{after}");
        assert_ne!(
            after["tools"]["report"]["generation"], first["tools"]["report"]["generation"],
            "{after}"
        );
        // Every state reached a client as an app.updated, ending in the ready one.
        let mut published = Vec::new();
        while let Ok(event) = events.try_recv() {
            if event.event == "app.updated" {
                published.push((
                    event.data["models"]["state"].clone(),
                    event.data["tools"]["state"].clone(),
                ));
            }
        }
        assert_eq!(
            published.first(),
            Some(&(json!("updating"), json!("checking"))),
            "{published:?}"
        );
        assert_eq!(
            published.last(),
            Some(&(json!("ready"), json!("ready"))),
            "{published:?}"
        );
        // One runtime per generation was asked for the report.
        let asked = std::fs::read_to_string(prompts.path()).unwrap();
        assert_eq!(
            asked
                .lines()
                .filter(|line| line.starts_with("/jouzu-image-refresh"))
                .count(),
            2,
            "{asked}"
        );
        pool.stop();
        manager.stop_all();
    }

    /// #249: turning image generation off needs no provider.
    #[tokio::test]
    async fn the_image_switch_turns_off_with_no_provider() {
        let (manager, home, _workspace) = manager(50);
        let app = app(manager);
        let off = call(
            app,
            request(Method::PATCH, "/v1/tools")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "image": { "enabled": false } }).to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(off.0, StatusCode::OK, "{}", off.2);
        let file: Value = serde_json::from_str(
            &std::fs::read_to_string(home.path().join("data").join("agent").join("tools.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(file, json!({ "image": { "enabled": false } }));
    }

    #[tokio::test]
    async fn tools_and_mcp_endpoints_read_host_state() {
        let (manager, home, _workspace) = manager(50);
        let agent = home.path().join("data").join("agent");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(
            agent.join("tools.json"),
            json!({ "reviewTools": ["generate_image"], "image": { "provider": "shisa" } })
                .to_string(),
        )
        .unwrap();
        std::fs::write(
            agent.join("mcp.json"),
            json!({ "mcpServers": { "local": { "command": "node", "exposure": "eager" } } })
                .to_string(),
        )
        .unwrap();
        let app = app(manager);

        let tools = call(
            app.clone(),
            request(Method::GET, "/v1/tools")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(tools.0, StatusCode::OK, "{}", tools.2);
        assert!(tools.2.contains("generate_image"));

        let patch = |body: Value| {
            request(Method::PATCH, "/v1/tools")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let saved = call(
            app.clone(),
            patch(json!({ "image": { "provider": "shisa", "model": "gemini-3-pro-image", "size": "2K", "maxImages": 2 } })),
        )
        .await;
        assert_eq!(saved.0, StatusCode::OK, "{}", saved.2);
        let image =
            |body: &str| serde_json::from_str::<Value>(body).unwrap()["settings"]["image"].clone();
        assert_eq!(image(&saved.2)["size"], "2K");

        // Changing only the size leaves the provider and model as they were.
        let sized = call(app.clone(), patch(json!({ "image": { "size": "4K" } }))).await;
        assert_eq!(sized.0, StatusCode::OK, "{}", sized.2);
        assert_eq!(
            image(&sized.2),
            json!({ "enabled": true, "provider": "shisa", "model": "gemini-3-pro-image", "size": "4K", "maxImages": 2 })
        );
        let file: Value =
            serde_json::from_str(&std::fs::read_to_string(agent.join("tools.json")).unwrap())
                .unwrap();
        assert_eq!(file["reviewTools"], json!(["generate_image"]));

        // An empty provider means "not chosen" and is saved.
        let empty = call(
            app.clone(),
            patch(json!({ "image": { "provider": "", "model": "" } })),
        )
        .await;
        assert_eq!(empty.0, StatusCode::OK, "{}", empty.2);
        assert_eq!(image(&empty.2)["provider"], "");

        // Types and ranges are checked; nothing else is.
        for refused in [
            json!({ "enabled": "no" }),
            json!({ "maxImages": 11 }),
            json!({ "size": "9K" }),
            json!({ "model": "bad model!" }),
            json!({ "colour": "red" }),
        ] {
            let answer = call(app.clone(), patch(json!({ "image": refused }))).await;
            assert_eq!(answer.0, StatusCode::BAD_REQUEST, "{refused}: {}", answer.2);
        }

        let mcp = call(
            app,
            request(Method::GET, "/v1/mcp").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(mcp.0, StatusCode::OK, "{}", mcp.2);
        assert!(mcp.2.contains("\"transport\":\"Local\""), "{}", mcp.2);
        assert!(mcp.2.contains("\"exposure\":\"eager\""), "{}", mcp.2);
    }

    #[tokio::test]
    async fn history_rows_and_done_carry_blocks() {
        let (manager, _home, workspace) = manager(100);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let app = app(manager);
        let (mut rx, reader) = subscribe(app, &session.id).await;
        let _ = next_event(&mut rx, "session.snapshot").await;

        session.send("blocks-1", "hello").unwrap();
        let start = next_event(&mut rx, "message.start").await;
        assert_eq!(start["role"], "assistant", "{start}");
        let done = next_event(&mut rx, "message.done").await;
        assert!(done["blocks"].is_array(), "{done}");

        wait_status(&session, Status::Idle).await;
        let history = session.history(50, None);
        let rows = history["messages"].as_array().unwrap();
        assert!(rows.iter().all(|row| row["blocks"].is_array()), "{history}");
        assert!(rows.iter().any(|row| row["kind"] == "user"));
        assert!(rows.iter().any(|row| row["kind"] == "assistant"));
        reader.abort();
    }

    #[tokio::test]
    async fn assistant_blocks_include_thinking_and_tools() {
        let (manager, _home, workspace) = manager_with_env(50, &[("FAKE_RUNTIME_TOOL", "1")]);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("blocks-2", "hello").unwrap();
        wait_status(&session, Status::Idle).await;
        let history = session.history(50, None);
        let rows = history["messages"].as_array().unwrap();
        // Each step of the run is its own reply; together they hold everything.
        let replies = rows
            .iter()
            .filter(|row| row["kind"] == "assistant")
            .collect::<Vec<_>>();
        assert_eq!(replies.len(), 2, "{history}");
        let types = replies
            .iter()
            .flat_map(|row| row["blocks"].as_array().unwrap().iter())
            .filter_map(|block| block["type"].as_str())
            .collect::<Vec<_>>();
        assert!(types.contains(&"thinking"), "{history}");
        assert!(types.contains(&"toolCall"), "{history}");
        assert!(types.contains(&"toolResult"), "{history}");
        let tool = rows.iter().find(|row| row["kind"] == "tool").unwrap();
        assert_eq!(tool["tool"]["status"], "ok", "{tool}");
    }

    /// Polls the session summary while a run goes on and records each step state
    /// it shows, in order, until the session is idle again.
    async fn step_states(session: &crate::session::Session) -> Vec<Value> {
        let mut seen: Vec<Value> = Vec::new();
        for _ in 0..2000 {
            let step = session.summary()["activeTurn"]["step"].clone();
            if !step.is_null() && seen.last() != Some(&step) {
                seen.push(step);
            }
            if session.status() == Status::Idle && !seen.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        seen
    }

    #[tokio::test]
    async fn a_run_of_several_steps_keeps_each_step_as_its_own_reply() {
        let (manager, home, workspace) = manager_with_env(
            50,
            &[("FAKE_RUNTIME_STEPS", "3"), ("FAKE_RUNTIME_DELAY_MS", "25")],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let app = app(manager.clone());
        let (mut rx, reader) = subscribe(app, &session.id).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        session.send("steps-1", "go").unwrap();
        let states = step_states(&session).await;
        let mut starts = Vec::new();
        let mut done = Vec::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            match event.0.as_str() {
                "message.start" => starts.push(event.1["step"].clone()),
                "message.done" => {
                    done.push((event.1["step"].clone(), event.1["stopReason"].clone()))
                }
                "turn.end" => break,
                _ => {}
            }
        }
        reader.abort();
        // The client hears each step begin and end.
        assert_eq!(starts, vec![json!(1), json!(2), json!(3)]);
        assert_eq!(
            done,
            vec![
                (json!(1), json!("toolUse")),
                (json!(2), json!("toolUse")),
                (json!(3), json!("stop"))
            ]
        );
        // The summary says which step runs and what it is doing.
        let names = states
            .iter()
            .map(|step| step["state"].as_str().unwrap_or(""))
            .collect::<Vec<_>>();
        for state in ["waiting_model", "thinking", "writing", "tools"] {
            assert!(names.contains(&state), "{state} missing from {states:?}");
        }
        assert!(states.iter().any(|step| step["n"] == 3), "{states:?}");
        assert!(
            states.iter().any(|step| step["tools"]
                .as_array()
                .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "bash"))),
            "{states:?}"
        );
        // History: one reply per step, in order, reasoning kept, results on their calls.
        let history = session.history(50, None);
        let mut replies = history["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["kind"] == "assistant")
            .cloned()
            .collect::<Vec<_>>();
        replies.reverse();
        assert_eq!(replies.len(), 3, "{history}");
        for (index, reply) in replies.iter().enumerate() {
            let n = index + 1;
            assert_eq!(reply["step"], json!(n), "{reply}");
            let blocks = reply["blocks"].as_array().unwrap();
            assert!(
                blocks
                    .iter()
                    .any(|block| block["type"] == "thinking"
                        && block["text"] == format!("think {n}")),
                "{reply}"
            );
            if n < 3 {
                let call = format!("call-{n}");
                assert!(
                    blocks
                        .iter()
                        .any(|block| block["type"] == "toolCall" && block["toolCallId"] == call),
                    "{reply}"
                );
                assert!(
                    blocks.iter().any(|block| block["type"] == "toolResult"
                        && block["toolCallId"] == call
                        && block["ok"] == true),
                    "{reply}"
                );
            }
            assert_eq!(reply["usage"]["output"], json!(n), "{reply}");
        }
        // Each step's wait for the model is timed.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let log =
            std::fs::read_to_string(home.path().join("logs").join("host.log")).unwrap_or_default();
        assert_eq!(log.matches("\"step.start\"").count(), 3, "{log}");
        assert_eq!(log.matches("\"step.first_output\"").count(), 3, "{log}");
        assert_eq!(log.matches("\"tool.end\"").count(), 2, "{log}");
    }

    #[tokio::test]
    async fn a_provider_retry_shows_while_it_waits() {
        let (manager, _home, workspace) = manager_with_env(
            50,
            &[
                ("FAKE_RUNTIME_STEPS", "2"),
                ("FAKE_RUNTIME_STEP_RETRY", "1"),
                ("FAKE_RUNTIME_DELAY_MS", "60"),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("retry-1", "go").unwrap();
        let states = step_states(&session).await;
        let retry = states
            .iter()
            .find(|step| step["state"] == "retrying")
            .unwrap_or_else(|| panic!("no retry in {states:?}"));
        assert_eq!(retry["retry"]["attempt"], 1);
        assert_eq!(retry["retry"]["maxAttempts"], 3);
        assert_eq!(retry["retry"]["error"], "overloaded");
        let after = states
            .iter()
            .skip_while(|step| step["state"] != "retrying")
            .nth(1)
            .unwrap();
        assert_eq!(after["state"], "waiting_model", "{states:?}");
        assert!(after["retry"].is_null(), "{states:?}");
    }

    #[tokio::test]
    async fn a_tool_cut_off_by_stop_reads_as_interrupted() {
        let (manager, _home, workspace) = manager_with_env(
            50,
            &[
                ("FAKE_RUNTIME_STEPS", "3"),
                ("FAKE_RUNTIME_HANG_TOOL", "1"),
                ("FAKE_RUNTIME_DELAY_MS", "15"),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let app = app(manager.clone());
        let (mut rx, reader) = subscribe(app, &session.id).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        session.send("hang-1", "go").unwrap();
        for _ in 0..300 {
            let step = session.summary()["activeTurn"]["step"].clone();
            if step["state"] == "tools" && step["tools"][0]["id"] == "call-2" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            session.summary()["activeTurn"]["step"]["tools"][0]["id"],
            "call-2"
        );
        session.interrupt().unwrap();
        let closed = loop {
            let event = next_event(&mut rx, "tool.result").await;
            if event["toolCallId"] == "call-2" {
                break event;
            }
        };
        assert_eq!(closed["interrupted"], true);
        wait_status(&session, Status::Idle).await;
        reader.abort();
        let history = session.history(50, None);
        let rows = history["messages"].as_array().unwrap();
        let tool = rows.iter().find(|row| row["id"] == "tool:call-2").unwrap();
        assert_eq!(tool["tool"]["status"], "interrupted", "{tool}");
        let reply = rows
            .iter()
            .find(|row| row["kind"] == "assistant" && row["step"] == 2)
            .unwrap();
        assert!(
            reply["blocks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|block| block["type"] == "toolResult"
                    && block["toolCallId"] == "call-2"
                    && block["interrupted"] == true),
            "{reply}"
        );
        // Nothing is left looking busy.
        assert!(
            !rows.iter().any(|row| row["tool"]["status"] == "running"),
            "{history}"
        );
    }

    #[tokio::test]
    async fn an_extension_failure_is_a_notice_not_a_session_error_and_a_stale_context_race_is_neither(
    ) {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let app = app(manager.clone());
        let (mut rx, reader) = subscribe(app, &session.id).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut errors = Vec::new();
        for (id, text) in [
            (
                "stale-1",
                "EXTERR extension ctx is stale after session replacement",
            ),
            ("boom-1", "EXTERR flow guard crashed"),
        ] {
            wait_status(&session, Status::Idle).await;
            session.send(id, text).unwrap();
            loop {
                let (name, data) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .expect("timed out")
                    .expect("stream closed");
                assert_ne!(
                    name, "error",
                    "an extension failure is not a session error: {data}"
                );
                if name == "session.notice" && data["source"] == "extension" {
                    errors.push(data);
                } else if name == "turn.end" {
                    break;
                }
            }
        }
        reader.abort();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["message"], "flow guard crashed");
        assert_eq!(errors[0]["level"], "error");
        // The run it happened in carries on and the session stays usable.
        assert_eq!(session.status(), Status::Idle);
        assert!(session.summary()["failure"].is_null());
    }

    #[tokio::test]
    async fn a_refused_prompt_is_that_message_failure_only() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session
            .send("refused-1", "REFUSE Request history is full")
            .unwrap();
        wait_until(|| !session.summary()["failedTurn"].is_null()).await;
        let summary = session.summary();
        // The message that got no reply carries the runtime's own words.
        assert_eq!(
            summary["failedTurn"]["clientMessageId"], "refused-1",
            "{summary}"
        );
        assert_eq!(
            summary["failedTurn"]["error"]["code"], "prompt-refused",
            "{summary}"
        );
        assert_eq!(
            summary["failedTurn"]["error"]["text"], "Request history is full",
            "{summary}"
        );
        // Nothing else: the session is not failed and no session-wide error is published.
        assert!(
            summary["failure"].is_null() && summary["activeTurn"].is_null(),
            "{summary}"
        );
        wait_status(&session, Status::Idle).await;
        let (events, _) = session.events_after(1);
        assert!(
            events.iter().all(|event| event.event != "error"),
            "{events:?}"
        );
        // The next message clears it.
        session.send("after-1", "hello").unwrap();
        assert!(session.summary()["failedTurn"].is_null());
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_refused_slash_command_is_its_answer_and_leaves_the_failed_message() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session
            .send("refused-1", "REFUSE Request history is full")
            .unwrap();
        wait_until(|| !session.summary()["failedTurn"].is_null()).await;
        wait_status(&session, Status::Idle).await;
        // The command meant to rescue it is refused: that is the command's answer.
        session
            .send("command-1", "/refuse nothing to clear")
            .unwrap();
        wait_until(|| {
            session.events_after(1).0.iter().any(|event| {
                event.event == "session.command_done" && event.data["id"] == "command-1"
            })
        })
        .await;
        let (events, _) = session.events_after(1);
        let done = events
            .iter()
            .find(|event| event.event == "session.command_done" && event.data["id"] == "command-1")
            .unwrap();
        assert_eq!(done.data["success"], false, "{:?}", done.data);
        assert_eq!(done.data["error"], "nothing to clear", "{:?}", done.data);
        wait_status(&session, Status::Idle).await;
        // The failed message, and its Retry, are still the refused message.
        let summary = session.summary();
        assert_eq!(
            summary["failedTurn"]["clientMessageId"], "refused-1",
            "{summary}"
        );
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_refused_stop_says_so_at_stop_and_the_run_goes_on() {
        let (manager, _home, workspace) = manager_with_env(
            200,
            &[
                ("FAKE_RUNTIME_DELAY_MS", "60"),
                ("FAKE_RUNTIME_REFUSE_ABORT", "1"),
            ],
        );
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session
            .send("first", "a reply that is long enough to stop part way")
            .unwrap();
        wait_until(|| session.summary()["activeTurn"]["phase"] == "running").await;
        assert_eq!(session.interrupt().unwrap()["status"], "cancelling");
        wait_until(|| session.summary()["activeTurn"]["stopError"] == "abort refused").await;
        let summary = session.summary();
        // Not "Stopping…" forever: the run is running, and Stop says why it did not stop.
        assert_eq!(summary["activeTurn"]["phase"], "running", "{summary}");
        assert!(summary["failure"].is_null(), "{summary}");
        wait_status(&session, Status::Idle).await;
        manager.stop_all();
    }

    #[tokio::test]
    async fn model_and_thinking_endpoints_update_the_session() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let app = app(manager);
        let model = call(
            app.clone(),
            request(Method::POST, &format!("/v1/sessions/{}/model", session.id))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "provider": "fixture", "model": "model" }).to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(model.0, StatusCode::OK, "{}", model.2);
        assert!(model.2.contains("fixture-model"), "{}", model.2);

        let thinking = call(
            app,
            request(
                Method::POST,
                &format!("/v1/sessions/{}/thinking", session.id),
            )
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "level": "high" }).to_string()))
            .unwrap(),
        )
        .await;
        assert_eq!(thinking.0, StatusCode::OK, "{}", thinking.2);
        // The level in effect is the one the runtime reports, not an echo.
        assert!(!thinking.2.contains("\"high\""), "{}", thinking.2);
        for _ in 0..100 {
            if session.summary()["thinkingLevel"] == "high" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(session.summary()["thinkingLevel"], "high");
    }

    #[tokio::test]
    async fn the_session_shows_the_runtime_model_and_its_lists() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        // Known before the session is ready: the runtime's own answer.
        let summary = session.summary();
        assert_eq!(summary["model"]["state"], "ready", "{summary}");
        assert_eq!(summary["model"]["id"], "model", "{summary}");
        assert_eq!(summary["model"]["name"], "fixture-model", "{summary}");
        // The lists are the same runtime's, unchanged. They come in separate
        // answers, so wait for both.
        for _ in 0..100 {
            let summary = session.summary();
            if summary["models"]
                .as_array()
                .is_some_and(|models| models.len() == 2)
                && summary["thinkingLevels"]
                    .as_array()
                    .is_some_and(|levels| !levels.is_empty())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let summary = session.summary();
        assert_eq!(summary["models"][1]["id"], "other", "{summary}");
        assert_eq!(
            summary["thinkingLevels"],
            json!(["off", "low", "high"]),
            "{summary}"
        );
        session.select_model("fixture", "other").await.unwrap();
        assert_eq!(session.summary()["model"]["id"], "other");
        assert_eq!(session.summary()["model"]["name"], "Fixture Other");
        session.select_thinking("high").await.unwrap();
        // The runtime reports the level it set.
        for _ in 0..100 {
            if session.summary()["thinkingLevel"] == "high" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(session.summary()["thinkingLevel"], "high");
    }

    #[tokio::test]
    async fn a_session_whose_runtime_has_no_model_cannot_send() {
        let (manager, _home, workspace) = manager_with_env(50, &[("FAKE_RUNTIME_NO_MODEL", "1")]);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        assert_eq!(session.summary()["model"], json!({ "state": "none" }));
        let refused = session.send("first", "hello").unwrap_err();
        assert_eq!(refused.code, "no-model");
        assert!(!refused.retryable);
        assert_eq!(session.status(), Status::Idle);
    }

    #[tokio::test]
    async fn a_message_sent_before_the_runtime_reports_a_model_waits_for_it() {
        let (manager, _home, workspace) = manager(50);
        let path = workspace.path().to_str().unwrap();
        // No runtime has answered for it: the host holds no model of its own.
        let pending = manager.create_pending(path, None, None).unwrap();
        assert_eq!(pending.summary()["model"], json!({ "state": "resolving" }));
        // Sending is never refused for a model still on its way: the message waits.
        pending.send("first", "hello").unwrap();
        // A pick made now is the client's choice, handed over once the runtime lists it.
        let picked = pending.select_model("fixture", "other").await.unwrap();
        assert_eq!(picked["pending"], true);
        let refused = pending.select_thinking("low").await.unwrap_err();
        assert_eq!(refused.code, "model-resolving");
        assert_eq!(pending.summary()["model"]["state"], "resolving");
    }

    #[tokio::test]
    async fn a_new_conversation_sends_its_first_message_on_the_picked_model() {
        let log = tempfile::NamedTempFile::new().unwrap();
        let log_path = log.path().to_string_lossy().into_owned();
        let (manager, _home, workspace) =
            manager_with_env(50, &[("FAKE_RUNTIME_PROMPT_MODEL_LOG", log_path.as_str())]);
        let path = workspace.path().to_str().unwrap();
        // The client's last pick comes with the new conversation; the message is
        // sent at once, before the runtime has answered anything.
        let session = manager.create_pending(path, None, None).unwrap();
        session.request_model("fixture", "other");
        session.attach_early();
        session.send("first", "hello").unwrap();
        wait_until(|| {
            session.history(50, None)["messages"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["kind"] == "assistant"))
                && session.status() == Status::Idle
        })
        .await;
        assert_eq!(session.summary()["model"]["id"], "other");
        // The runtime received the prompt on the picked model, never its own first.
        assert_eq!(std::fs::read_to_string(log.path()).unwrap().trim(), "other");
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_pick_the_runtime_does_not_list_leaves_its_own_model() {
        let (manager, _home, workspace) = manager(50);
        let path = workspace.path().to_str().unwrap();
        let session = manager.create_pending(path, None, None).unwrap();
        session.request_model("gone", "removed");
        session.attach_early();
        session.send("first", "hello").unwrap();
        wait_until(|| {
            session.history(50, None)["messages"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["kind"] == "assistant"))
                && session.status() == Status::Idle
        })
        .await;
        assert_eq!(session.summary()["model"]["id"], "model");
        assert_eq!(session.summary()["model"]["state"], "ready");
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_message_to_a_runtime_without_a_model_fails_where_it_was_sent() {
        let (manager, _home, workspace) = manager_with_env(50, &[("FAKE_RUNTIME_NO_MODEL", "1")]);
        let path = workspace.path().to_str().unwrap();
        let session = manager.create_pending(path, None, None).unwrap();
        session.attach_early();
        session.send("first", "hello").unwrap();
        wait_until(|| session.summary()["failedTurn"]["error"]["code"] == "no-model").await;
        let summary = session.summary();
        assert!(summary["activeTurn"].is_null(), "{summary}");
        assert_eq!(summary["model"]["state"], "none");
        assert!(
            summary["failure"].is_null(),
            "only the message failed: {summary}"
        );
    }

    #[tokio::test]
    async fn a_configuration_change_reaches_open_sessions() {
        let models = tempfile::NamedTempFile::new().unwrap();
        let write = |list: Value| std::fs::write(models.path(), list.to_string()).unwrap();
        write(json!([
            { "name": "fixture-model", "provider": "fixture", "id": "model" },
            { "name": "Fixture Other", "provider": "fixture", "id": "other" },
        ]));
        let file = models.path().to_string_lossy().into_owned();
        let (manager, _home, workspace) =
            manager_with_env(50, &[("FAKE_RUNTIME_MODELS_FILE", file.as_str())]);
        let path = workspace.path().to_str().unwrap();
        let session = manager.create_pending(path, None, None).unwrap();
        session.attach_early();
        wait_status(&session, Status::Idle).await;
        wait_until(|| session.summary()["models"].as_array().map_or(0, Vec::len) == 2).await;
        session.select_model("fixture", "other").await.unwrap();
        // Settings changed: a model added, a limit edited.
        write(json!([
            { "name": "fixture-model", "provider": "fixture", "id": "model" },
            { "name": "Fixture Other", "provider": "fixture", "id": "other", "contextWindow": 1000 },
            { "name": "Added", "provider": "fixture", "id": "added" },
        ]));
        recycle_warm_runtime(&manager);
        wait_until(|| session.summary()["models"].as_array().map_or(0, Vec::len) == 3).await;
        wait_status(&session, Status::Idle).await;
        let summary = session.summary();
        assert_eq!(summary["models"][1]["contextWindow"], 1000, "{summary}");
        // The new conversation keeps the model it showed.
        assert_eq!(summary["model"]["id"], "other", "{summary}");
        assert_eq!(summary["model"]["state"], "ready", "{summary}");
        session.send("after", "hello").unwrap();
        wait_status(&session, Status::Idle).await;
        manager.stop_all();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_restarted_runtime_keeps_the_sessions_model() {
        let models = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            models.path(),
            json!([
                { "name": "fixture-model", "provider": "fixture", "id": "model" },
                { "name": "Fixture Other", "provider": "fixture", "id": "other" },
            ])
            .to_string(),
        )
        .unwrap();
        let file = models.path().to_string_lossy().into_owned();
        let (manager, _home, workspace) =
            manager_with_env(50, &[("FAKE_RUNTIME_MODELS_FILE", file.as_str())]);
        let session = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        session.attach_early();
        // A window shows it.
        let _stream = manager.connect_client("window");
        manager.hold("window", &session.id);
        wait_status(&session, Status::Idle).await;
        wait_until(|| session.summary()["models"].as_array().map_or(0, Vec::len) == 2).await;
        session.select_model("fixture", "other").await.unwrap();
        let pid = session.runtime_pid().unwrap();
        std::process::Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .status()
            .unwrap();
        // The host restarts the runtime; the new one starts on its own first
        // model, and the session's model is handed back to it.
        wait_until(|| session.runtime_pid().is_some_and(|now| now != pid)).await;
        wait_until(|| {
            session.summary()["model"]["state"] == "ready" && session.status() == Status::Idle
        })
        .await;
        assert_eq!(
            session.summary()["model"]["id"],
            "other",
            "{}",
            session.summary()
        );
        manager.stop_all();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_run_that_ends_where_nobody_looks_is_listed_until_shown() {
        let (manager, _home, workspace) = manager(50);
        let folder = workspace.path().to_str().unwrap();
        let shown = manager.create_pending(folder, None, None).unwrap();
        shown.attach_early();
        let background = manager.create_pending(folder, None, None).unwrap();
        background.attach_early();
        let _stream = manager.connect_client("window");
        manager.hold("window", &background.id);
        manager.hold("window", &shown.id);
        for session in [&shown, &background] {
            wait_status(session, Status::Idle).await;
            session.send(&format!("m-{}", session.id), "hello").unwrap();
        }
        let answered = |session: &Arc<crate::session::Session>| {
            session.status() == Status::Idle
                && session.saved_path().is_some()
                && session.history(50, None)["messages"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|row| row["kind"] == "assistant"))
        };
        wait_until(|| answered(&shown) && answered(&background)).await;
        // The run in view needs no mark; the one in the background ends finished.
        assert_eq!(
            shown.summary()["unseenRun"],
            Value::Null,
            "{}",
            shown.summary()
        );
        assert_eq!(
            background.summary()["unseenRun"]["outcome"],
            "done",
            "{}",
            background.summary()
        );
        let listed = manager.list();
        let row = listed
            .iter()
            .find(|row| row["sessionId"] == background.id.as_str())
            .unwrap();
        assert_eq!(row["unseenRun"]["outcome"], "done", "{row}");
        // Showing it is seeing it.
        manager.hold("window", &background.id);
        assert_eq!(background.summary()["unseenRun"], Value::Null);
        // A client that shows a saved session from its file says so.
        shown.send("again", "hello").unwrap();
        wait_until(|| shown.summary()["unseenRun"]["outcome"] == "done").await;
        manager.seen(&shown.saved_path().unwrap());
        assert_eq!(shown.summary()["unseenRun"], Value::Null);
        manager.stop_all();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_message_sent_while_the_runtime_recovers_is_held_and_answered() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        session.attach_early();
        let _stream = manager.connect_client("window");
        manager.hold("window", &session.id);
        session.send("first", "hello").unwrap();
        wait_until(|| {
            session.status() == Status::Idle
                && session.history(50, None)["messages"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|row| row["kind"] == "assistant"))
        })
        .await;
        let pid = session.runtime_pid().unwrap();
        std::process::Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .status()
            .unwrap();
        wait_until(|| session.status() == Status::Recovering).await;
        // The session is still there: its message is held, not refused.
        session.send("during", "again").unwrap();
        wait_until(|| {
            session.status() == Status::Idle
                && session.history(50, None)["messages"]
                    .as_array()
                    .is_some_and(|rows| {
                        rows.iter().filter(|row| row["kind"] == "assistant").count() == 2
                    })
        })
        .await;
        manager.stop_all();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_runtime_that_dies_under_a_session_nobody_uses_is_not_replaced_until_it_is_used() {
        let (manager, _home, workspace) = manager(50);
        let folder = workspace.path().to_str().unwrap();
        let shown = manager.create_pending(folder, None, None).unwrap();
        shown.attach_early();
        let left = manager.create_pending(folder, None, None).unwrap();
        left.attach_early();
        let _stream = manager.connect_client("window");
        // The window showed `left`, then moved to `shown`.
        manager.hold("window", &left.id);
        manager.hold("window", &shown.id);
        for session in [&shown, &left] {
            session
                .send(&format!("first-{}", session.id), "hello")
                .unwrap();
        }
        for session in [&shown, &left] {
            wait_until(|| {
                session.status() == Status::Idle
                    && session.history(50, None)["messages"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().any(|row| row["kind"] == "assistant"))
            })
            .await;
        }
        let (shown_pid, left_pid) = (shown.runtime_pid().unwrap(), left.runtime_pid().unwrap());
        for pid in [shown_pid, left_pid] {
            std::process::Command::new("kill")
                .arg("-9")
                .arg(pid.to_string())
                .status()
                .unwrap();
        }
        // The session the window shows gets a new runtime at once.
        wait_until(|| {
            shown.runtime_pid().is_some_and(|now| now != shown_pid)
                && shown.status() == Status::Idle
        })
        .await;
        // The one nobody uses waits for its next message, which it still takes.
        wait_until(|| left.status() == Status::Stopped).await;
        assert!(
            left.runtime_pid().is_none_or(|pid| pid == left_pid),
            "no new runtime"
        );
        left.send("again", "again").unwrap();
        wait_until(|| {
            left.status() == Status::Idle
                && left.history(50, None)["messages"]
                    .as_array()
                    .is_some_and(|rows| {
                        rows.iter().filter(|row| row["kind"] == "assistant").count() == 2
                    })
        })
        .await;
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_stopped_session_starts_again_for_a_message() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        session.attach_early();
        session.send("first", "hello").unwrap();
        wait_until(|| {
            session.status() == Status::Idle
                && session.history(50, None)["messages"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|row| row["kind"] == "assistant"))
        })
        .await;
        session.stop();
        assert_eq!(session.status(), Status::Stopped);
        // Its model stays on screen: nothing is on its way.
        assert_eq!(
            session.summary()["model"]["state"],
            "ready",
            "{}",
            session.summary()
        );
        assert_eq!(session.summary()["model"]["id"], "model");
        // The same session takes the message and starts a runtime for it.
        session.send("after-stop", "again").unwrap();
        wait_until(|| {
            session.status() == Status::Idle
                && session.history(50, None)["messages"]
                    .as_array()
                    .is_some_and(|rows| {
                        rows.iter().filter(|row| row["kind"] == "assistant").count() == 2
                    })
        })
        .await;
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_pick_on_a_stopped_session_waits_for_its_next_runtime() {
        let log = tempfile::NamedTempFile::new().unwrap();
        let log_path = log.path().to_string_lossy().into_owned();
        let (manager, _home, workspace) =
            manager_with_env(50, &[("FAKE_RUNTIME_PROMPT_MODEL_LOG", log_path.as_str())]);
        let session = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        session.attach_early();
        wait_status(&session, Status::Idle).await;
        wait_until(|| session.summary()["models"].as_array().map_or(0, Vec::len) == 2).await;
        // A pick still on its way when the runtime goes does not stay "resolving".
        session.request_model("fixture", "other");
        session.stop();
        let stopped = session.summary();
        assert_eq!(stopped["model"]["state"], "ready", "{stopped}");
        assert_eq!(stopped["model"]["id"], "other", "{stopped}");
        // A pick made while stopped is shown at once and used by the next runtime.
        session.select_model("fixture", "other").await.unwrap();
        session.send("after-stop", "hello").unwrap();
        wait_until(|| {
            session.status() == Status::Idle
                && session.history(50, None)["messages"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|row| row["kind"] == "assistant"))
        })
        .await;
        assert_eq!(session.summary()["model"]["id"], "other");
        assert_eq!(std::fs::read_to_string(log.path()).unwrap().trim(), "other");
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_new_conversation_shows_the_runtimes_last_answer_before_its_own() {
        let (manager, _home, workspace) = manager(50);
        let path = workspace.path().to_str().unwrap();
        let first = manager.create(path, None, None).unwrap();
        wait_status(&first, Status::Idle).await;
        wait_until(|| first.summary()["models"].as_array().map_or(0, Vec::len) == 2).await;
        // Before its runtime answers, the next one shows the list and model the
        // runtimes last reported, and the client's pick by its listed name.
        // It has no runtime yet, so nothing is on its way: it shows that model.
        let next = manager.create_pending(path, None, None).unwrap();
        let summary = next.summary();
        assert_eq!(summary["model"]["state"], "ready", "{summary}");
        assert_eq!(summary["model"]["id"], "model", "{summary}");
        assert_eq!(summary["models"].as_array().unwrap().len(), 2, "{summary}");
        next.request_model("fixture", "other");
        assert_eq!(next.summary()["model"]["name"], "Fixture Other");
        // Once its runtime starts, the same model is what it expects.
        next.attach_early();
        let starting = next.summary();
        if starting["model"]["state"] == "resolving" {
            assert_eq!(
                starting["model"]["expected"]["name"], "Fixture Other",
                "{starting}"
            );
        }
        // A configuration change forgets what the runtimes said.
        manager.forget_known_models();
        let after = manager.create_pending(path, None, None).unwrap();
        assert!(after.summary()["models"].as_array().unwrap().is_empty());
        assert!(after.summary()["model"].get("id").is_none());
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_rejected_model_switch_leaves_the_session_usable() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let refused = session
            .select_model("fixture", "missing")
            .await
            .unwrap_err();
        assert_eq!(refused.code, "model-unavailable");
        assert!(
            refused.message.contains("Model not found"),
            "{}",
            refused.message
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(session.status(), Status::Idle);
        assert_eq!(session.summary()["model"]["id"], "model");
        session.send("after-switch", "hello").unwrap();
        wait_status(&session, Status::Idle).await;
        assert!(session.send("again", "hello").is_ok());
    }

    #[tokio::test]
    async fn a_saved_conversation_that_names_no_model_shows_the_runtimes_start_model_at_rest() {
        let (manager, _home, workspace) = manager(50);
        // A runtime has answered which model it starts with.
        let first = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&first, Status::Idle).await;
        // Written by an older version: no model change, no reply with a model.
        let header = json!({ "type": "session", "version": 1, "id": "old", "timestamp": "2026-01-01T00:00:00Z", "cwd": workspace.path().to_string_lossy() });
        let user = json!({ "type": "message", "message": { "role": "user", "content": "hi" } });
        let file = workspace.path().join("old.jsonl");
        std::fs::write(&file, format!("{header}\n{user}\n")).unwrap();
        let session = manager
            .create_pending(
                workspace.path().to_str().unwrap(),
                Some(file.to_string_lossy().into_owned()),
                None,
            )
            .unwrap();
        // Nothing is on its way without a runtime: never a spinner.
        let model = &session.info()["model"];
        assert_eq!(model["state"], "ready", "{model}");
        assert_eq!(model["id"], first.info()["model"]["id"], "{model}");
        // While its runtime starts, the model it is expected to report is that one too.
        session.attach_early();
        let opening = &session.info()["model"];
        if opening["state"] == "resolving" {
            assert_eq!(
                opening["expected"]["id"],
                first.info()["model"]["id"],
                "{opening}"
            );
        }
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_saved_conversation_written_with_plain_text_content_shows_its_history() {
        let (manager, _home, workspace) = manager(50);
        let header = json!({ "type": "session", "version": 1, "id": "old", "timestamp": "2026-01-01T00:00:00Z", "cwd": workspace.path().to_string_lossy() });
        let user = json!({ "type": "message", "message": { "role": "user", "content": "Session from an older version" } });
        let reply = json!({ "type": "message", "message": { "role": "assistant", "content": "An answer written by an older version." } });
        let file = workspace.path().join("old.jsonl");
        std::fs::write(&file, format!("{header}\n{user}\n{reply}\n")).unwrap();
        let session = manager
            .create_pending(
                workspace.path().to_str().unwrap(),
                Some(file.to_string_lossy().into_owned()),
                None,
            )
            .unwrap();
        session.open_saved_history();
        let rows = session.history(50, None)["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut texts: Vec<&str> = rows.iter().filter_map(|row| row["text"].as_str()).collect();
        texts.sort_unstable();
        assert_eq!(
            texts,
            [
                "An answer written by an older version.",
                "Session from an older version"
            ],
            "{rows:?}"
        );
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_saved_conversation_keeps_the_model_it_used() {
        let (manager, _home, workspace) = manager(50);
        let header = json!({ "type": "session", "version": 3, "id": "saved-model", "timestamp": "2026-01-01T00:00:00Z", "cwd": workspace.path().to_string_lossy() });
        let change = json!({ "type": "model_change", "id": "c1", "parentId": null, "timestamp": "2026-01-01T00:00:01Z", "provider": "fixture", "modelId": "own-model" });
        let file = workspace.path().join("saved.jsonl");
        std::fs::write(&file, format!("{header}\n{change}\n")).unwrap();
        let session = manager
            .create(
                workspace.path().to_str().unwrap(),
                Some(file.to_string_lossy().into_owned()),
                None,
            )
            .unwrap();
        // Until its runtime answers, it shows the model its file (the runtime's
        // own record) says it last used; only the runtime's answer decides.
        let opening = session.info();
        assert_eq!(opening["model"]["state"], "resolving", "{opening}");
        assert_eq!(opening["model"]["expected"]["id"], "own-model", "{opening}");
        wait_status(&session, Status::Idle).await;
        assert_eq!(
            session.info()["model"]["id"],
            "own-model",
            "{}",
            session.info()
        );
        assert_eq!(
            session.info()["model"]["state"],
            "ready",
            "{}",
            session.info()
        );
    }

    #[tokio::test]
    async fn a_new_session_takes_the_warm_runtime_and_the_pool_starts_the_next() {
        let (manager, _home, workspace) = manager(50);
        let pool = manager.enable_warm_runtime().expect("warm pool");
        let _aim = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        let status = pool.wait_settled(Duration::from_secs(10)).await;
        assert_eq!(status["state"], "ready", "{status}");
        let warm_pid = status["pid"].as_u64().unwrap() as u32;
        let session = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        session.attach_early();
        assert_eq!(session.runtime_pid(), Some(warm_pid));
        wait_status(&session, Status::Idle).await;
        wait_model_state(&session, "ready").await;
        session.send("first", "hello").unwrap();
        wait_status(&session, Status::Idle).await;
        let next = pool.wait_settled(Duration::from_secs(10)).await;
        assert_eq!(next["state"], "ready", "{next}");
        assert_ne!(next["pid"].as_u64().unwrap() as u32, warm_pid);
        assert_eq!(next["taken"], 1);
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_new_session_takes_over_its_warm_runtimes_own_session() {
        // Every switch is refused: a new conversation must not need one.
        let (manager, _home, workspace) =
            manager_with_env(50, &[("FAKE_RUNTIME_SWITCH_ERROR", "switch refused")]);
        let pool = manager.enable_warm_runtime().expect("warm pool");
        let folder = workspace.path().to_str().unwrap();
        let _aim = manager.create_pending(folder, None, None).unwrap();
        let status = pool.wait_settled(Duration::from_secs(10)).await;
        assert_eq!(status["state"], "ready", "{status}");
        let sessions = manager.runtime_home().join("state").join("sessions");
        let before: Vec<std::path::PathBuf> = std::fs::read_dir(&sessions)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        let session = manager.create_pending(folder, None, None).unwrap();
        session.attach_early();
        // Its file is known the moment it takes the runtime, and it is the
        // runtime's own blank session: no file of the host's.
        let path = session.info()["sessionPath"]
            .as_str()
            .expect("path at once")
            .to_string();
        assert!(
            before.contains(&std::path::PathBuf::from(&path)),
            "{path} not in {before:?}"
        );
        session.send("first", "hello").unwrap();
        wait_until(|| {
            session.status() == Status::Idle
                && session.history(50, None)["messages"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|row| row["kind"] == "assistant"))
        })
        .await;
        assert!(
            session.summary()["failure"].is_null(),
            "{}",
            session.summary()
        );
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_conversation_from_this_run_stays_listed_after_it_leaves_the_table() {
        let (manager, _home, workspace) = manager(50);
        // The saved list is read once, before the conversation exists.
        assert!(manager.persisted(None, false).is_empty());
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("m1", "hello").unwrap();
        wait_status(&session, Status::Idle).await;
        let path = session.info()["sessionPath"]
            .as_str()
            .expect("path")
            .to_string();
        // What the runtime saves of the turn.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(
            &mut file,
            b"{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n",
        )
        .unwrap();
        drop(file);
        manager.reap_idle(IdleLimits::all(Duration::ZERO));
        assert!(manager.get(&session.id).is_none(), "released");
        let listed = manager.persisted(None, false);
        assert!(
            listed.iter().any(|entry| entry["sessionPath"]
                .as_str()
                .is_some_and(|value| crate::session::canonical_path(&path) == value)),
            "{path} missing from {listed:?}"
        );
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_refused_sign_in_is_kept_for_its_provider_until_a_reply_is_answered() {
        let refusal = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(refusal.path(), "401 Unauthorized: invalid api key").unwrap();
        let file = refusal.path().to_string_lossy().to_string();
        let (manager, _home, workspace) =
            manager_with_env(50, &[("FAKE_RUNTIME_REPLY_ERROR_FILE", file.as_str())]);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("m1", "hello").unwrap();
        wait_until(|| {
            session.history(50, None)["messages"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["errorCode"] == "auth"))
        })
        .await;
        assert_eq!(
            manager.providers().view()["fixture"]["text"],
            "401 Unauthorized: invalid api key"
        );
        wait_status(&session, Status::Idle).await;
        std::fs::write(refusal.path(), "").unwrap();
        session.send("m2", "again").unwrap();
        wait_until(|| manager.providers().view().get("fixture").is_none()).await;
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_new_session_starts_its_runtime_at_once_without_a_warm_one() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        session.attach_early();
        assert_ne!(session.status(), Status::Pending);
        wait_status(&session, Status::Idle).await;
        assert_eq!(session.summary()["model"]["state"], "ready");
        assert!(session.runtime_pid().is_some());
        session.send("m1", "hello").unwrap();
        wait_status(&session, Status::Idle).await;
        manager.stop_all();
    }

    #[tokio::test]
    async fn the_model_list_endpoint_relays_the_warm_runtime() {
        let (manager, _home, workspace) = manager(50);
        let app = app(manager.clone());
        // A session's runtime may predate a settings change: it is never asked.
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        // Without a warm runtime: the latest list a runtime answered.
        wait_until(|| session.summary()["models"].as_array().map_or(0, Vec::len) == 2).await;
        let known = call(
            app.clone(),
            request(Method::GET, "/v1/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(known.0, StatusCode::OK, "{}", known.2);
        manager.forget_known_models();
        let none = call(
            app.clone(),
            request(Method::GET, "/v1/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(none.0, StatusCode::SERVICE_UNAVAILABLE, "{}", none.2);
        let pool = manager.enable_warm_runtime().expect("warm pool");
        pool.aim(&std::fs::canonicalize(workspace.path()).unwrap());
        pool.wait_settled(Duration::from_secs(10)).await;
        let listed = call(
            app,
            request(Method::GET, "/v1/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(listed.0, StatusCode::OK, "{}", listed.2);
        let body: Value = serde_json::from_str(&listed.2).unwrap();
        assert_eq!(body["models"][0]["id"], "model", "{body}");
        assert_eq!(body["models"][1]["id"], "other", "{body}");
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_new_session_no_client_ever_showed_follows_the_idle_rule() {
        // An API caller without an event stream: its new session keeps its
        // runtime for the idle time, not only until the next reaper pass.
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_model_state(&session, "ready").await;
        manager.reap_idle(IdleLimits::all(Duration::from_secs(3600)));
        assert!(manager.get(&session.id).is_some());
        manager.reap_idle(IdleLimits::all(Duration::ZERO));
        assert!(manager.get(&session.id).is_none());
    }

    #[tokio::test]
    async fn an_untouched_new_session_nobody_shows_gives_its_runtime_back() {
        let (manager, _home, workspace) = manager(50);
        let pool = manager.enable_warm_runtime().expect("warm pool");
        let folder = workspace.path().to_str().unwrap();
        let _aim = manager.create_pending(folder, None, None).unwrap();
        pool.wait_settled(Duration::from_secs(10)).await;
        let left = manager.create_pending(folder, None, None).unwrap();
        left.attach_early();
        wait_status(&left, Status::Idle).await;
        let _stream = manager.connect_client("window");
        manager.hold("window", &left.id);
        // Shown by a client: kept.
        manager.reap_idle(IdleLimits::all(Duration::from_secs(3600)));
        assert!(manager.get(&left.id).is_some());
        // Used: kept until the usual idle time.
        let used = manager.create_pending(folder, None, None).unwrap();
        used.attach_early();
        wait_model_state(&used, "ready").await;
        used.send("u1", "hello").unwrap();
        wait_status(&used, Status::Idle).await;
        // The client moves on: the untouched one is released at once, the used one is not.
        manager.hold("window", &used.id);
        let left_file = left
            .session_path
            .lock()
            .unwrap()
            .clone()
            .expect("a new session has a file");
        let used_file = used
            .session_path
            .lock()
            .unwrap()
            .clone()
            .expect("a new session has a file");
        manager.reap_idle(IdleLimits::all(Duration::from_secs(3600)));
        assert!(manager.get(&left.id).is_none());
        assert_eq!(left.status(), Status::Stopped);
        assert!(manager.get(&used.id).is_some());
        // #92: the never-used one leaves no file; the used one keeps its own.
        wait_until(|| !std::path::Path::new(&left_file).exists()).await;
        assert!(std::path::Path::new(&used_file).exists());
        manager.stop_all();
    }

    /// #93: visiting many sessions does not keep a runtime for each. Once the
    /// window moves on and the idle limit passes, only the session it shows
    /// keeps one (besides the warm pool).
    #[tokio::test]
    async fn sessions_the_window_left_give_their_runtimes_back() {
        let (manager, _home, workspace) = manager(50);
        let folder = workspace.path().to_str().unwrap();
        let _stream = manager.connect_client("window");
        let mut visited = Vec::new();
        for n in 0..5 {
            let path = workspace.path().join(format!("s{n}.jsonl"));
            let session = manager
                .create(folder, Some(path.to_string_lossy().into_owned()), None)
                .unwrap();
            manager.hold("window", &session.id);
            wait_status(&session, Status::Idle).await;
            session.send(&format!("m{n}"), "hello").unwrap();
            wait_status(&session, Status::Idle).await;
            visited.push(session);
        }
        let limits = IdleLimits {
            idle: Duration::ZERO,
            pending: Duration::from_secs(3600),
            released_hold: Duration::from_secs(3600),
        };
        manager.reap_idle(limits);
        let live: Vec<_> = visited
            .iter()
            .filter(|session| session.runtime_pid().is_some() && session.status() == Status::Idle)
            .collect();
        assert_eq!(live.len(), 1, "only the shown session keeps its runtime");
        assert_eq!(live[0].id, visited[4].id);
        for session in &visited[..4] {
            assert_eq!(session.status(), Status::Stopped);
            assert!(manager.get(&session.id).is_none());
        }
        manager.stop_all();
    }

    /// #92: a new session left before anything was sent, with no runtime
    /// (nothing was warm), leaves no file once it is reaped or the host exits.
    #[tokio::test]
    async fn a_new_session_never_used_leaves_no_file() {
        let (manager, _home, workspace) = manager(50);
        let folder = workspace.path().to_str().unwrap();
        // A new session's file is its runtime's own blank session.
        let left = manager.create_pending(folder, None, None).unwrap();
        left.attach_early();
        wait_until(|| left.session_path.lock().unwrap().is_some()).await;
        let left_file = left
            .session_path
            .lock()
            .unwrap()
            .clone()
            .expect("a new session has a file");
        let kept = manager.create_pending(folder, None, None).unwrap();
        kept.attach_early();
        wait_until(|| kept.session_path.lock().unwrap().is_some()).await;
        let kept_file = kept
            .session_path
            .lock()
            .unwrap()
            .clone()
            .expect("a new session has a file");
        wait_status(&left, Status::Idle).await;
        wait_status(&kept, Status::Idle).await;
        assert!(std::path::Path::new(&left_file).exists());
        let _stream = manager.connect_client("window");
        manager.hold("window", &kept.id);
        manager.reap_idle(IdleLimits::all(Duration::ZERO));
        assert!(
            std::path::Path::new(&kept_file).exists(),
            "shown by a client: kept"
        );
        assert!(
            matches!(left.status(), Status::Cancelled | Status::Stopped),
            "{:?}",
            left.status()
        );
        assert!(!std::path::Path::new(&left_file).exists());
        // A file that holds a conversation is never removed, whatever the host thinks.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&kept_file)
            .and_then(|mut file| {
                std::io::Write::write_all(
                    &mut file,
                    b"{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
                )
            })
            .unwrap();
        manager.shutdown();
        assert!(std::path::Path::new(&kept_file).exists());
    }

    /// #93: a saved conversation stopped before its start ran (the start is
    /// spawned) must not start a runtime that nobody owns.
    #[tokio::test]
    async fn a_session_stopped_before_its_start_runs_starts_no_runtime() {
        let (manager, _home, workspace) = manager(50);
        let path = workspace.path().join("old.jsonl");
        let session = manager
            .create(
                workspace.path().to_str().unwrap(),
                Some(path.to_string_lossy().into_owned()),
                None,
            )
            .unwrap();
        session.stop();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(session.status(), Status::Stopped);
        assert_eq!(session.runtime_pid(), None);
    }

    /// A preparation that applies the fake runtime's profile (writes the file
    /// that tells it the profile is applied), after `delay`, counting its runs.
    fn applying_preparer(
        applied: std::path::PathBuf,
        delay: Duration,
        runs: Arc<std::sync::atomic::AtomicUsize>,
    ) -> runtime::warm::Preparer {
        Arc::new(move || {
            let applied = applied.clone();
            let runs = runs.clone();
            Box::pin(async move {
                runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::time::sleep(delay).await;
                std::fs::write(&applied, "applied").map_err(|error| error.to_string())
            })
        })
    }

    /// #94: no runtime starts before the home is prepared, the pool's or a
    /// session's own; then they start side by side, and none applies the
    /// profile (none takes its lock).
    #[tokio::test]
    async fn runtimes_start_only_once_the_home_is_prepared_then_side_by_side() {
        let locks = tempfile::tempdir().unwrap();
        let lock = locks.path().join("profile.lock");
        let applied = locks.path().join("applied");
        let (manager, _home, workspace) = manager_with_env(
            50,
            &[
                ("FAKE_RUNTIME_PROFILE_LOCK", lock.to_str().unwrap()),
                ("FAKE_RUNTIME_PROFILE_APPLIED", applied.to_str().unwrap()),
                ("FAKE_RUNTIME_START_DELAY_MS", "300"),
            ],
        );
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        manager.prepare_with(applying_preparer(
            applied.clone(),
            Duration::from_millis(800),
            runs.clone(),
        ));
        let pool = manager.enable_warm_runtime().expect("warm pool");
        let status = pool.status();
        assert_eq!(status["state"], "starting", "{status}");
        assert_eq!(status["step"], "prepare", "{status}");
        assert_eq!(status["warm"], 0, "{status}");
        let folder = workspace.path().to_str().unwrap();
        // A session with nothing to take waits for the preparation too.
        let first = manager
            .create(
                folder,
                Some(
                    workspace
                        .path()
                        .join("a.jsonl")
                        .to_string_lossy()
                        .into_owned(),
                ),
                None,
            )
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            first.runtime_pid(),
            None,
            "no runtime before the home is prepared"
        );
        assert!(pool.must_wait(), "{}", pool.status());
        wait_status(&first, Status::Idle).await;
        // Prepared once; from now on runtimes start beside each other.
        assert!(!pool.must_wait());
        let second = manager
            .create(
                folder,
                Some(
                    workspace
                        .path()
                        .join("b.jsonl")
                        .to_string_lossy()
                        .into_owned(),
                ),
                None,
            )
            .unwrap();
        wait_status(&second, Status::Idle).await;
        assert_ne!(second.runtime_pid(), first.runtime_pid());
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!lock.exists());
        manager.stop_all();
    }

    /// #269 #146: what a stopped start left behind before. The fake runtime
    /// applies an unapplied profile under a lock, like the runtime; the pool
    /// stops the scratch runtime while it holds the lock (the window names its
    /// folder), and every start after it fails on that lock.
    #[tokio::test]
    async fn without_preparation_a_runtime_stopped_while_it_starts_leaves_the_lock() {
        let locks = tempfile::tempdir().unwrap();
        let lock = locks.path().join("profile.lock");
        let (manager, _home, workspace) = manager_with_env(
            50,
            &[
                ("FAKE_RUNTIME_PROFILE_LOCK", lock.to_str().unwrap()),
                ("FAKE_RUNTIME_PROFILE_MS", "3000"),
            ],
        );
        let pool = manager.enable_warm_runtime().expect("warm pool");
        wait_until(|| lock.exists()).await;
        pool.aim(workspace.path());
        wait_until(|| pool.status()["state"] == "failed").await;
        let error = pool.status()["error"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(
            error.contains("another profile operation is in progress"),
            "{error}"
        );
        manager.stop_all();
    }

    /// #269 #146: with the home prepared, stopping runtimes while they start
    /// (aimed elsewhere, recycled after each of several quick settings changes)
    /// leaves nothing behind: the next runtime starts and answers.
    #[tokio::test]
    async fn with_the_home_prepared_a_runtime_stopped_while_it_starts_leaves_nothing() {
        let locks = tempfile::tempdir().unwrap();
        let lock = locks.path().join("profile.lock");
        let applied = locks.path().join("applied");
        let (manager, _home, workspace) = manager_with_env(
            50,
            &[
                ("FAKE_RUNTIME_PROFILE_LOCK", lock.to_str().unwrap()),
                ("FAKE_RUNTIME_PROFILE_APPLIED", applied.to_str().unwrap()),
                ("FAKE_RUNTIME_PROFILE_MS", "3000"),
                ("FAKE_RUNTIME_START_DELAY_MS", "400"),
            ],
        );
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        manager.prepare_with(applying_preparer(
            applied.clone(),
            Duration::ZERO,
            runs.clone(),
        ));
        let pool = manager.enable_warm_runtime().expect("warm pool");
        wait_until(|| pool.status()["warm"] == 1).await;
        pool.aim(workspace.path());
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            pool.recycle();
        }
        let status = pool.wait_settled(Duration::from_secs(10)).await;
        assert_eq!(status["state"], "ready", "{status}");
        assert!(!lock.exists());
        // Recycling is not a reason to prepare again: the host wrote the change.
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
        manager.stop_all();
    }

    /// A preparation that fails is the start-up screen's reason, not a silent
    /// wait; a retry prepares again. A new installation is prepared again too.
    #[tokio::test]
    async fn a_failed_preparation_is_shown_with_its_reason_and_retried() {
        let (manager, _home, workspace) = manager(50);
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = runs.clone();
        manager.prepare_with(Arc::new(move || {
            let run = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if run == 0 {
                    Err("C:\\data\\agent\\settings.json: EPERM (open)".to_string())
                } else {
                    Ok(())
                }
            })
        }));
        let pool = manager.enable_warm_runtime().expect("warm pool");
        let status = pool.wait_settled(Duration::from_secs(10)).await;
        assert_eq!(status["state"], "failed", "{status}");
        assert_eq!(
            status["error"],
            "C:\\data\\agent\\settings.json: EPERM (open)"
        );
        assert!(status["step"].is_null(), "{status}");
        // The client's retry (aim) prepares again.
        pool.reset_failures();
        pool.aim(workspace.path());
        let status = pool.wait_settled(Duration::from_secs(10)).await;
        assert_eq!(status["state"], "ready", "{status}");
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 2);
        // A replaced installation is prepared before its first runtime.
        pool.stop();
        pool.resume();
        assert_eq!(pool.status()["step"], "prepare");
        let status = pool.wait_settled(Duration::from_secs(10)).await;
        assert_eq!(status["state"], "ready", "{status}");
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 3);
        manager.stop_all();
    }

    #[tokio::test]
    async fn opening_an_old_session_takes_the_warm_runtime() {
        let (manager, _home, workspace) = manager(50);
        let pool = manager.enable_warm_runtime().expect("warm pool");
        let status = pool.wait_settled(Duration::from_secs(10)).await;
        let warm_pid = status["pid"].as_u64().unwrap() as u32;
        let path = workspace.path().join("old.jsonl");
        let session = manager
            .create(
                workspace.path().to_str().unwrap(),
                Some(path.to_string_lossy().into_owned()),
                None,
            )
            .unwrap();
        wait_status(&session, Status::Idle).await;
        assert_eq!(session.runtime_pid(), Some(warm_pid));
        session.send("old", "hello").unwrap();
        wait_status(&session, Status::Idle).await;
        manager.stop_all();
    }

    /// An installation that "installs" the fake runtime: the fixture as the
    /// bundled Node's script and as the app's entry. Held by `gate` while it runs.
    struct FixtureInstaller {
        root: PathBuf,
        gate: Arc<std::sync::Mutex<()>>,
    }

    impl FixtureInstaller {
        fn present(&self) -> bool {
            crate::session::managed_node_path(&self.root).is_file()
                && self.root.join("app/bootstrap.mjs").is_file()
        }
    }

    impl installation::Installer for FixtureInstaller {
        fn inspect(&self) -> installation::Found {
            if self.present() {
                installation::Found::Current {
                    version: "0.2.5".into(),
                    node_version: None,
                }
            } else {
                installation::Found::Absent
            }
        }
        fn files_present(&self) -> bool {
            self.present()
        }
        fn install(
            &self,
            _action: installation::Action,
            progress: &dyn Fn(Value),
        ) -> Result<String, String> {
            progress(json!({ "phase": "packages" }));
            let _gate = self.gate.lock().unwrap();
            let node = crate::session::managed_node_path(&self.root);
            if !node.is_file() {
                std::fs::create_dir_all(node.parent().unwrap()).unwrap();
                std::fs::copy(RuntimeSpec::node_script(&fixture()).program, &node).unwrap();
            }
            std::fs::create_dir_all(self.root.join("app")).unwrap();
            std::fs::copy(fixture(), self.root.join("app/bootstrap.mjs")).unwrap();
            Ok("0.2.5".into())
        }
    }

    /// A managed host as `main` wires it, with the fixture installer.
    fn installed_manager(
        managed: &std::path::Path,
    ) -> (
        Arc<SessionManager>,
        Arc<installation::Installation>,
        Arc<std::sync::Mutex<()>>,
    ) {
        let manager = Arc::new(SessionManager::managed(
            managed.to_path_buf(),
            managed.to_path_buf(),
            managed.join("data"),
            None,
            50,
            None,
        ));
        let gate = Arc::new(std::sync::Mutex::new(()));
        let installation = installation::Installation::new(
            FixtureInstaller {
                root: managed.to_path_buf(),
                gate: gate.clone(),
            },
            None,
        );
        manager.use_installation(installation.clone());
        let handle = tokio::runtime::Handle::current();
        {
            let manager = manager.clone();
            let handle = handle.clone();
            installation.before_replace(move || {
                let _runtime = handle.enter();
                manager.stop_all();
            });
        }
        {
            let manager = manager.clone();
            installation.on_ready(move || {
                let _runtime = handle.enter();
                manager.runtime_installed();
            });
        }
        (manager, installation, gate)
    }

    async fn wait_installed(installation: &installation::Installation) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !installation.is_ready() {
            assert!(Instant::now() < deadline, "{}", installation.view());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// ADR 0029 (and #87): on a first launch the host installs the runtime
    /// itself. A session asked for meanwhile is refused with the installation's
    /// state, not with missing files; once it is `ready`, the warm runtime
    /// starts and sessions run, without a host restart.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_host_installs_the_runtime_and_refuses_sessions_until_it_is_ready() {
        let managed = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let (manager, installation, gate) = installed_manager(managed.path());
        assert_eq!(installation.view()["state"], "absent");
        // The host binary asks for a warm runtime at start, before the install.
        assert!(manager.enable_warm_runtime().is_none());
        let held = gate.lock().unwrap();
        installation.begin();
        let error = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .err()
            .expect("not installed yet");
        assert_eq!(error.code, "runtime-not-ready", "{}", error.message);
        assert_eq!(
            error.details.as_ref().unwrap()["installation"]["state"],
            "installing"
        );
        // Files written while the installation runs are not used yet.
        assert!(manager.node_executable().is_none());
        drop(held);
        wait_installed(&installation).await;

        let pool = manager
            .warm_runtime()
            .expect("the warm pool started with the installation");
        let status = pool.wait_settled(Duration::from_secs(10)).await;
        assert_eq!(status["state"], "ready", "{status}");
        let session = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .expect("the installed runtime is used");
        assert_eq!(manager.runtime_app(), Some(managed.path().join("app")));
        session.attach_early();
        wait_model_state(&session, "ready").await;
        session.send("first", "hello").unwrap();
        wait_status(&session, Status::Idle).await;
        manager.stop_all();
    }

    /// The runtime's files disappear while the host runs: the next session
    /// start finds that out, the installation is installed again on its own,
    /// and the warm runtime comes back with it.
    #[tokio::test(flavor = "multi_thread")]
    async fn runtime_files_removed_while_the_host_runs_are_installed_again() {
        let managed = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let (manager, installation, _gate) = installed_manager(managed.path());
        manager.enable_warm_runtime();
        installation.begin();
        wait_installed(&installation).await;
        manager
            .warm_runtime()
            .unwrap()
            .wait_settled(Duration::from_secs(10))
            .await;

        std::fs::remove_dir_all(managed.path().join("app")).unwrap();
        let error = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .err()
            .expect("the files are gone");
        assert_eq!(error.code, "runtime-not-ready");
        wait_installed(&installation).await;
        let status = manager
            .warm_runtime()
            .unwrap()
            .wait_settled(Duration::from_secs(10))
            .await;
        assert_eq!(status["state"], "ready", "{status}");
        let session = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .expect("installed again");
        session.attach_early();
        wait_model_state(&session, "ready").await;
        manager.stop_all();
    }

    /// Any client can see and start the installation: `AppView.installation`
    /// and `POST /v1/runtime/{action}`. A host given its runtime has none.
    #[tokio::test(flavor = "multi_thread")]
    async fn clients_see_the_installation_and_can_ask_for_it() {
        let managed = tempfile::tempdir().unwrap();
        let (sessions, installation, gate) = installed_manager(managed.path());
        let control = Arc::new(
            control::ControlManager::new(
                managed.path(),
                managed.path(),
                None,
                &managed.path().join("data"),
                None,
            )
            .expect("control manager"),
        );
        control.watch_installation(installation.clone());
        let state = AppState {
            token: Arc::new("a".repeat(64)),
            port: 40123,
            dist: managed.path().to_path_buf(),
            started: Instant::now(),
            version: "0.1.0".to_string(),
            sessions,
            control,
            events: events::EventHub::new(),
            web: Arc::new(web_access::WebAccess::disabled()),
        };
        let (status, _, body) = call(
            router(state.clone()),
            request(Method::GET, "/v1/app").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["installation"]["state"],
            "absent"
        );

        let held = gate.lock().unwrap();
        let (status, _, body) = call(
            router(state.clone()),
            request(Method::POST, "/v1/runtime/install")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let answer: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(answer["started"], true);
        assert_eq!(answer["installation"]["state"], "installing");
        // Asking again while it runs changes nothing.
        let (_, _, body) = call(
            router(state.clone()),
            request(Method::POST, "/v1/runtime/repair")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["started"],
            false
        );
        let (status, _, body) = call(
            router(state.clone()),
            request(Method::POST, "/v1/sessions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "workspacePath": managed.path() }).to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let refusal: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(refusal["error"]["code"], "runtime-not-ready");
        assert_eq!(refusal["error"]["installation"]["state"], "installing");
        drop(held);
        wait_installed(&installation).await;
        let (_, _, body) = call(
            router(state.clone()),
            request(Method::GET, "/v1/app").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["installation"]["state"],
            "ready"
        );
        let (status, _, _) = call(
            router(state.clone()),
            request(Method::POST, "/v1/runtime/unknown")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        state.sessions.stop_all();

        let (given, _home, _workspace) = manager(50);
        let (status, _, body) = call(
            app(given),
            request(Method::POST, "/v1/runtime/install")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.contains("runtime-not-managed"));
    }

    /// The warm runtime a session took dies while attaching. The session's hold
    /// on the pool ("attaching") went with that runtime: the runtime it starts
    /// next must not wait for it, which would be waiting for itself.
    #[tokio::test]
    async fn a_session_whose_warm_runtime_dies_while_attaching_starts_another() {
        let marker = tempfile::tempdir().unwrap();
        let marker = marker.path().join("exited");
        let (manager, _home, workspace) = manager_with_env(
            50,
            &[
                ("FAKE_RUNTIME_EXIT_ON_SWITCH_ONCE", marker.to_str().unwrap()),
                ("FAKE_RUNTIME_START_DELAY_MS", "300"),
            ],
        );
        // Taken while still starting.
        let pool = manager.enable_warm_runtime().expect("warm pool");
        assert_eq!(pool.status()["state"], "starting");
        let path = workspace.path().join("old.jsonl");
        let session = manager
            .create(
                workspace.path().to_str().unwrap(),
                Some(path.to_string_lossy().into_owned()),
                None,
            )
            .unwrap();
        wait_until(|| marker.exists()).await;
        wait_status(&session, Status::Idle).await;
        session.send("old", "hello").unwrap();
        wait_until(|| conversation(&session).last().map(String::as_str) == Some("assistant:hello"))
            .await;
        manager.stop_all();
    }

    /// The entry session takes the only warm runtime while it is still starting.
    /// Until that session has attached, the pool starts nothing else, but it is
    /// not idle: it reads "starting" until the next runtime is ready, so the
    /// start-up screen covers that start and the next new session finds a ready
    /// runtime (0016).
    #[tokio::test]
    async fn the_pool_reads_starting_while_a_session_attaches_until_the_next_is_ready() {
        let (manager, _home, workspace) =
            manager_with_env(50, &[("FAKE_RUNTIME_START_DELAY_MS", "500")]);
        let pool = manager.enable_warm_runtime().expect("warm pool");
        let session = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        session.attach_early();
        assert_eq!(pool.status()["attaching"], 1, "{}", pool.status());
        assert_eq!(pool.status()["state"], "starting", "{}", pool.status());
        let settled = pool.wait_settled(Duration::from_secs(10)).await;
        let settled = if settled["state"] == "starting" {
            pool.wait_settled(Duration::from_secs(10)).await
        } else {
            settled
        };
        assert_eq!(settled["state"], "ready", "{settled}");
        assert_ne!(
            settled["pid"].as_u64().map(|pid| pid as u32),
            session.runtime_pid(),
            "{settled}"
        );
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_session_takes_a_warm_runtime_that_is_still_starting() {
        let (manager, _home, workspace) =
            manager_with_env(50, &[("FAKE_RUNTIME_START_DELAY_MS", "500")]);
        let pool = manager.enable_warm_runtime().expect("warm pool");
        let session = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        assert_eq!(pool.status()["state"], "starting");
        let warm_pid = pool.status()["pid"].as_u64().unwrap() as u32;
        session.attach_early();
        wait_model_state(&session, "ready").await;
        session.send("first", "hello").unwrap();
        assert_eq!(session.runtime_pid(), Some(warm_pid));
        wait_status(&session, Status::Idle).await;
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_warm_runtime_that_exits_is_reported_and_sessions_still_start() {
        let (manager, _home, workspace) = manager_with_env(
            50,
            &[
                ("FAKE_RUNTIME_EXIT_ON_START_MS", "5"),
                ("FAKE_RUNTIME_START_DELAY_MS", "50"),
            ],
        );
        let pool = manager.enable_warm_runtime().expect("warm pool");
        let first = pool.wait_settled(Duration::from_secs(10)).await;
        let dead = first["pid"].as_u64();
        // The fixture answers, then exits: a warm runtime that dies unused is
        // dropped, never handed to a session; after repeated deaths the pool
        // reports the failure and stops trying.
        tokio::time::sleep(Duration::from_millis(300)).await;
        // On a slow machine the first one can die before it answers: then
        // there is no pid to compare, only the failure below.
        if dead.is_some() {
            assert_ne!(pool.status()["pid"].as_u64(), dead, "{}", pool.status());
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while pool.status()["state"] != "failed" && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let status = pool.status();
        assert_eq!(status["state"], "failed", "{status}");
        assert!(status["pid"].is_null(), "{status}");
        assert!(
            status["error"].as_str().unwrap().contains("exited"),
            "{status}"
        );
        manager.stop_all();
        let _ = workspace;
    }

    #[tokio::test]
    async fn the_warm_runtime_state_is_served_and_can_be_waited_for() {
        let (manager, _home, _workspace) =
            manager_with_env(50, &[("FAKE_RUNTIME_START_DELAY_MS", "300")]);
        manager.enable_warm_runtime();
        let app = app(manager.clone());
        let (status, _, body) = call(
            app,
            request(Method::GET, "/v1/runtime/warm?waitMs=10000")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["state"], "ready", "{value}");
        assert!(value["readyMs"].as_u64().unwrap() >= 300, "{value}");
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_new_session_aims_the_warm_runtime_at_its_folder() {
        let (manager, _home, workspace) = manager(50);
        let pool = manager.enable_warm_runtime().expect("warm pool");
        let scratch = pool.wait_settled(Duration::from_secs(10)).await;
        assert_eq!(scratch["state"], "ready", "{scratch}");
        let session = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        let aimed = pool.wait_settled(Duration::from_secs(10)).await;
        assert_eq!(aimed["state"], "ready", "{aimed}");
        assert_ne!(aimed["pid"], scratch["pid"]);
        // A folder no session has used yet is spelled plainly (`C:\x`, not the
        // `\\?\C:\x` that canonicalize gives on Windows).
        let folder = std::fs::canonicalize(workspace.path()).unwrap();
        let plain = folder.to_string_lossy();
        assert_eq!(aimed["workspace"], plain.trim_start_matches("\\\\?\\"));
        session.attach_early();
        wait_model_state(&session, "ready").await;
        session.send("first", "hello").unwrap();
        assert_eq!(
            session.runtime_pid(),
            Some(aimed["pid"].as_u64().unwrap() as u32)
        );
        wait_status(&session, Status::Idle).await;
        // The next warm runtime is for the same folder, and remembered.
        let next = pool.wait_settled(Duration::from_secs(10)).await;
        assert_eq!(next["workspace"], aimed["workspace"]);
        manager.stop_all();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_requests_start_one_warm_runtime_and_never_read_off() {
        // The process start runs outside the pool's lock. Until its slot exists
        // the pool must still say "starting" and must not start a second one.
        let (manager, _home, workspace) =
            manager_with_env(50, &[("FAKE_RUNTIME_START_DELAY_MS", "400")]);
        let pool = manager.enable_warm_runtime().expect("warm pool");
        let folder = std::fs::canonicalize(workspace.path()).unwrap();
        let mut threads = Vec::new();
        for n in 0..8 {
            let pool = pool.clone();
            let folder = folder.clone();
            let handle = tokio::runtime::Handle::current();
            threads.push(std::thread::spawn(move || {
                let _entered = handle.enter();
                let mut seen = Vec::new();
                for _ in 0..20 {
                    if n % 2 == 0 {
                        pool.aim(&folder)
                    } else {
                        pool.fill()
                    }
                    seen.push(pool.status());
                }
                seen
            }));
        }
        for thread in threads {
            for status in thread.join().unwrap() {
                assert_ne!(status["state"], "off", "{status}");
                let starting = status["slots"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|slot| slot["ready"] == false)
                    .count();
                assert!(starting <= 1, "{status}");
            }
        }
        let status = pool.status();
        assert_ne!(status["state"], "off", "{status}");
        manager.stop_all();
    }

    #[tokio::test]
    async fn each_recent_folder_keeps_a_warm_runtime() {
        let (manager, _home, workspace) = manager(50);
        let pool = manager.enable_warm_runtime().expect("warm pool");
        let a = std::fs::canonicalize(workspace.path()).unwrap().join("a");
        let b = std::fs::canonicalize(workspace.path()).unwrap().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        pool.aim(&a);
        pool.aim(&b);
        let count = |folder: &Path| {
            pool.status()["slots"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|slot| {
                    slot["ready"] == true && slot["workspace"] == folder.to_string_lossy().as_ref()
                })
                .count()
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while pool.status()["ready"] != 4 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(pool.status()["ready"], 4, "{}", pool.status());
        assert_eq!(count(&b), 3, "{}", pool.status());
        assert_eq!(count(&a), 1, "{}", pool.status());
        // A session in the older folder gets that folder's runtime.
        let session = manager
            .create_pending(a.to_str().unwrap(), None, None)
            .unwrap();
        session.attach_early();
        wait_model_state(&session, "ready").await;
        session.send("in-a", "hello").unwrap();
        wait_status(&session, Status::Idle).await;
        // Its runtime's own session file names the folder as the runtime spells
        // it (on Windows without the `\\?\` prefix canonicalize adds): the same place.
        assert!(
            crate::runtime::warm::same_place(&pool.folders()[0], &a),
            "opening a session makes its folder the most recent: {:?}",
            pool.folders()
        );
        manager.stop_all();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_old_session_runs_in_the_folder_text_its_file_records() {
        // Pi treats two spellings of one folder as two folders; the runtime must
        // start in the spelling the session file records, and warm for it next.
        let (manager, _home, workspace) = manager(50);
        let pool = manager.enable_warm_runtime().expect("warm pool");
        let alias = tempfile::tempdir().unwrap();
        let spelled = alias.path().join("same-folder");
        std::os::unix::fs::symlink(workspace.path(), &spelled).unwrap();
        let file = workspace.path().join("old.jsonl");
        std::fs::write(
            &file,
            format!(
                "{}\n",
                json!({ "type": "session", "version": 3, "id": "old", "timestamp": "2026-01-01T00:00:00Z", "cwd": spelled.to_string_lossy() })
            ),
        )
        .unwrap();
        let session = manager
            .create(
                workspace.path().to_str().unwrap(),
                Some(file.to_string_lossy().into_owned()),
                None,
            )
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let next = pool.wait_settled(Duration::from_secs(10)).await;
        assert_eq!(
            next["workspace"],
            spelled.to_string_lossy().as_ref(),
            "{next}"
        );
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_file_nobody_wrote_in_is_not_listed() {
        // Warm runtimes and unused new sessions leave header-only files; they must
        // not crowd conversations out of the saved list.
        let (manager, _home, workspace) = manager(50);
        let directory = manager.runtime_home().join("state").join("sessions");
        std::fs::create_dir_all(&directory).unwrap();
        let cwd = workspace.path().to_string_lossy().replace('\\', "/");
        std::fs::write(
            directory.join("blank.jsonl"),
            format!("{{\"type\":\"session\",\"cwd\":\"{cwd}\"}}\n"),
        )
        .unwrap();
        std::fs::write(
            directory.join("used.jsonl"),
            format!("{{\"type\":\"session\",\"cwd\":\"{cwd}\"}}\n{{\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n"),
        )
        .unwrap();
        let listed = manager.persisted(None, true);
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert!(listed[0]["sessionPath"]
            .as_str()
            .unwrap()
            .ends_with("used.jsonl"));
        assert!(listed[0].get("blank").is_none());
    }

    #[tokio::test]
    async fn a_saved_session_opens_readable_in_its_own_folder() {
        // The client is showing another folder; the conversation belongs to the
        // folder its file names, and its transcript (tool results included) is
        // there before any runtime answers.
        let (manager, _home, shown) = manager(50);
        let own = tempfile::tempdir().unwrap();
        let file = own.path().join("old.jsonl");
        let lines = [
            json!({ "type": "session", "version": 3, "id": "saved", "timestamp": "2026-01-01T00:00:00Z", "cwd": own.path().to_string_lossy() }),
            json!({ "type": "message", "message": { "role": "user", "content": [{ "type": "text", "text": "list the files" }] } }),
            json!({ "type": "message", "message": { "role": "assistant", "content": [{ "type": "toolCall", "id": "call-1", "name": "ls", "arguments": {} }] } }),
            json!({ "type": "message", "message": { "role": "toolResult", "toolCallId": "call-1", "toolName": "ls", "content": [{ "type": "text", "text": "a.txt" }], "isError": false } }),
            json!({ "type": "message", "message": { "role": "assistant", "content": [{ "type": "text", "text": "One file." }] } }),
        ];
        std::fs::write(
            &file,
            lines
                .iter()
                .map(|line| format!("{line}\n"))
                .collect::<String>(),
        )
        .unwrap();
        let session = manager
            .create(
                shown.path().to_str().unwrap(),
                Some(file.to_string_lossy().into_owned()),
                None,
            )
            .unwrap();
        let history = session.history(50, None);
        let rows = history["messages"].as_array().unwrap();
        assert_eq!(rows.len(), 3, "{history}");
        let texts: Vec<&str> = rows
            .iter()
            .rev()
            .filter_map(|row| row["text"].as_str())
            .collect();
        assert_eq!(texts, vec!["list the files", "", "One file."]);
        let call = rows
            .iter()
            .find(|row| row["blocks"][0]["type"] == "toolCall")
            .unwrap();
        assert_eq!(call["blocks"][1]["type"], "toolResult", "{call}");
        assert_eq!(call["blocks"][1]["result"]["content"][0]["text"], "a.txt");
        // The transcript's own last reply says how its last run ended (#214).
        assert_eq!(session.summary()["lastRun"]["outcome"], json!("completed"));
        let info = session.info();
        assert_eq!(info["title"], "list the files");
        assert_eq!(
            std::fs::canonicalize(info["workspacePath"].as_str().unwrap()).unwrap(),
            std::fs::canonicalize(own.path()).unwrap(),
        );
        wait_status(&session, Status::Idle).await;
        assert_eq!(
            session.history(50, None)["messages"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_saved_tool_call_with_no_result_reads_as_interrupted() {
        // The app closed while a tool ran: the saved file has the call, no result.
        let (manager, _home, shown) = manager(50);
        let own = tempfile::tempdir().unwrap();
        let file = own.path().join("cut.jsonl");
        let lines = [
            json!({ "type": "session", "version": 3, "id": "cut", "timestamp": "2026-01-01T00:00:00Z", "cwd": own.path().to_string_lossy() }),
            json!({ "type": "message", "message": { "role": "user", "content": [{ "type": "text", "text": "build it" }] } }),
            json!({ "type": "message", "message": { "role": "assistant", "content": [{ "type": "thinking", "thinking": "plan" }, { "type": "toolCall", "id": "call-9", "name": "bash", "arguments": {} }], "stopReason": "toolUse" } }),
        ];
        std::fs::write(
            &file,
            lines
                .iter()
                .map(|line| format!("{line}\n"))
                .collect::<String>(),
        )
        .unwrap();
        let session = manager
            .create(
                shown.path().to_str().unwrap(),
                Some(file.to_string_lossy().into_owned()),
                None,
            )
            .unwrap();
        let history = session.history(50, None);
        let reply = history["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "assistant")
            .unwrap()
            .clone();
        let blocks = reply["blocks"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "thinking", "{reply}");
        let result = blocks
            .iter()
            .find(|block| block["type"] == "toolResult")
            .unwrap();
        assert_eq!(result["toolCallId"], "call-9");
        assert_eq!(result["interrupted"], true);
        assert_eq!(result["ok"], false);
        assert_eq!(reply["stopReason"], "toolUse");
        // A file cut off mid-turn keeps that fact when it is reopened (#214).
        assert_eq!(session.summary()["lastRun"]["outcome"], json!("stopped"));
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_saved_file_waiting_for_a_reply_names_no_finished_run() {
        // #214: a message with no reply behind it is not a run that ended; the
        // status line must not call it stopped.
        let (manager, _home, shown) = manager(50);
        let own = tempfile::tempdir().unwrap();
        let file = own.path().join("waiting.jsonl");
        let lines = [
            json!({ "type": "session", "version": 3, "id": "waiting", "timestamp": "2026-01-01T00:00:00Z", "cwd": own.path().to_string_lossy() }),
            json!({ "type": "message", "message": { "role": "user", "content": [{ "type": "text", "text": "answer me" }] } }),
        ];
        std::fs::write(
            &file,
            lines
                .iter()
                .map(|line| format!("{line}\n"))
                .collect::<String>(),
        )
        .unwrap();
        let session = manager
            .create(
                shown.path().to_str().unwrap(),
                Some(file.to_string_lossy().into_owned()),
                None,
            )
            .unwrap();
        assert!(
            session.summary()["lastRun"].is_null(),
            "{}",
            session.summary()
        );
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_long_saved_session_pages_back_to_its_first_turn_and_branches_by_turn() {
        // #20: a long conversation (130 turns, each with a tool call) is read page
        // by page, newest first, until the first turn, with no gap or repeat. Each
        // row names its user turn, and branching through a turn copies that turn
        // whole (tool result and final reply included) and nothing after it.
        let (manager, _home, workspace) = manager(50);
        let directory = manager.runtime_home().join("state").join("sessions");
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("long.jsonl");
        let turns = 130usize;
        let mut lines = vec![
            json!({ "type": "session", "version": 3, "id": "long", "timestamp": "2026-01-01T00:00:00Z", "cwd": workspace.path().to_string_lossy() }),
        ];
        for turn in 1..=turns {
            let call = format!("call-{turn}");
            lines.push(json!({ "type": "message", "message": { "role": "user", "content": [{ "type": "text", "text": format!("question {turn}") }] } }));
            lines.push(json!({ "type": "message", "message": { "role": "assistant", "content": [{ "type": "toolCall", "id": call, "name": "ls", "arguments": {} }], "stopReason": "toolUse" } }));
            lines.push(json!({ "type": "message", "message": { "role": "toolResult", "toolCallId": call, "toolName": "ls", "content": [{ "type": "text", "text": "a.txt" }], "isError": false } }));
            lines.push(json!({ "type": "message", "message": { "role": "assistant", "content": [{ "type": "text", "text": format!("answer {turn}") }], "stopReason": "stop" } }));
        }
        std::fs::write(
            &file,
            lines
                .iter()
                .map(|line| format!("{line}\n"))
                .collect::<String>(),
        )
        .unwrap();
        let session = manager
            .create(
                workspace.path().to_str().unwrap(),
                Some(file.to_string_lossy().into_owned()),
                None,
            )
            .unwrap();

        let mut rows: Vec<Value> = Vec::new();
        let mut before = None;
        let mut pages = 0;
        loop {
            let page = session.history(200, before);
            pages += 1;
            let messages = page["messages"].as_array().unwrap();
            // Pages arrive newest first; the transcript reads oldest first.
            rows.splice(0..0, messages.iter().rev().cloned());
            match page["nextBefore"].as_u64() {
                Some(next) => before = Some(next),
                None => break,
            }
            assert!(pages < 10, "paging did not end");
        }
        assert_eq!(rows.len(), turns * 3, "every saved row is reachable");
        let cursors: Vec<u64> = rows
            .iter()
            .map(|row| row["cursor"].as_u64().unwrap())
            .collect();
        assert_eq!(
            cursors,
            (1..=(turns as u64 * 3)).collect::<Vec<_>>(),
            "no gap or repeat at page boundaries"
        );
        for (at, row) in rows.iter().enumerate() {
            assert_eq!(row["turn"].as_u64(), Some((at / 3 + 1) as u64), "{row}");
        }
        assert_eq!(rows[0]["text"], "question 1");
        assert_eq!(rows.last().unwrap()["text"], format!("answer {turns}"));

        let branch = manager.branch_session(file.to_str().unwrap(), 1).unwrap();
        let copied: Vec<Value> = std::fs::read_to_string(&branch)
            .unwrap()
            .lines()
            .skip(1)
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let roles: Vec<&str> = copied
            .iter()
            .filter_map(|entry| entry["message"]["role"].as_str())
            .collect();
        assert_eq!(roles, vec!["user", "assistant", "toolResult", "assistant"]);
        assert_eq!(copied[3]["message"]["content"][0]["text"], "answer 1");
        let last = manager
            .branch_session(file.to_str().unwrap(), turns)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&last).unwrap().lines().count(),
            lines.len()
        );
        assert!(manager.branch_session(file.to_str().unwrap(), 0).is_err());
        assert!(manager
            .branch_session(file.to_str().unwrap(), turns + 1)
            .is_err());
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_saved_session_preview_pages_back_with_turn_numbers() {
        // #20: an idle saved session is shown from its file. Its pages go back to
        // the first message with no gap or repeat, and each page says which user
        // turn it starts in.
        let (manager, _home, workspace) = manager(50);
        let directory = manager.runtime_home().join("state").join("sessions");
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("preview-long.jsonl");
        let mut lines = vec![json!({ "type": "session", "version": 3, "id": "p", "cwd": workspace.path().to_string_lossy() }).to_string()];
        for turn in 1..=130 {
            lines.push(json!({ "type": "message", "message": { "role": "user", "content": [{ "type": "text", "text": format!("q{turn}") }] } }).to_string());
            lines.push(json!({ "type": "message", "message": { "role": "assistant", "content": [{ "type": "toolCall", "id": format!("c{turn}"), "name": "ls", "arguments": {} }] } }).to_string());
            lines.push(json!({ "type": "message", "message": { "role": "toolResult", "toolCallId": format!("c{turn}"), "content": [{ "type": "text", "text": "x" }] } }).to_string());
            lines.push(json!({ "type": "message", "message": { "role": "assistant", "content": [{ "type": "text", "text": format!("a{turn}") }] } }).to_string());
        }
        std::fs::write(&file, lines.join("\n") + "\n").unwrap();
        let path = file.to_string_lossy().into_owned();
        let mut all: Vec<Value> = Vec::new();
        let mut before = None;
        let mut turns = Vec::new();
        loop {
            let page = manager.messages(&path, Some(200), before).unwrap();
            let messages = page["messages"].as_array().unwrap().clone();
            turns.push(page["turn"].as_u64().unwrap());
            all.splice(0..0, messages);
            match page["nextBefore"].as_u64() {
                Some(next) => before = Some(next as usize),
                None => break,
            }
        }
        assert_eq!(all.len(), 520);
        assert_eq!(
            turns,
            vec![80, 30, 0],
            "the newest page starts in turn 81, the next in turn 31"
        );
        assert_eq!(all[0]["content"][0]["text"], "q1");
        assert_eq!(all[519]["content"][0]["text"], "a130");
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_saved_session_larger_than_32_mib_shows_its_newest_messages() {
        // #20: the newest messages of a long session are at the end of its file.
        let (manager, _home, workspace) = manager(50);
        let directory = manager.runtime_home().join("state").join("sessions");
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("big.jsonl");
        let big = "x".repeat(33 * 1024 * 1024);
        let lines = [
            json!({ "type": "session", "version": 3, "id": "big", "cwd": workspace.path().to_string_lossy() }).to_string(),
            json!({ "type": "message", "message": { "role": "user", "content": [{ "type": "text", "text": big }] } }).to_string(),
            json!({ "type": "message", "message": { "role": "user", "content": [{ "type": "text", "text": "newest" }] } }).to_string(),
        ];
        std::fs::write(&file, lines.join("\n") + "\n").unwrap();
        let page = manager
            .messages(&file.to_string_lossy(), Some(1), None)
            .unwrap();
        assert_eq!(page["messages"][0]["content"][0]["text"], "newest");
        assert_eq!(page["turn"], 1);
        assert_eq!(page["nextBefore"], 1);
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_folder_is_named_with_the_spelling_its_sessions_use() {
        let (manager, _home, workspace) = manager(50);
        let folder = std::fs::canonicalize(workspace.path()).unwrap();
        // An older session spells the folder differently: on Windows the verbatim
        // `\\?\C:\x` that canonicalize gives (a verbatim path takes no `/`), elsewhere
        // with a trailing slash.
        let spelled = if folder.to_string_lossy().starts_with("\\\\?\\") {
            folder.to_string_lossy().into_owned()
        } else {
            format!("{}/", folder.to_string_lossy())
        };
        let directory = manager.runtime_home().join("state").join("sessions");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("older.jsonl"),
            format!(
                "{}\n",
                json!({ "type": "session", "version": 3, "id": "older", "timestamp": "2026-01-01T00:00:00Z", "cwd": spelled })
            ),
        )
        .unwrap();
        assert_eq!(manager.folder_text(&folder), spelled);
    }

    #[tokio::test]
    async fn a_copy_of_an_open_conversation_is_refused_at_once() {
        let (manager, _home, workspace) = manager(50);
        let header = json!({ "type": "session", "version": 3, "id": "same-conversation", "timestamp": "2026-01-01T00:00:00Z", "cwd": workspace.path().to_string_lossy() });
        let first = workspace.path().join("first.jsonl");
        let copy = workspace.path().join("copy.jsonl");
        std::fs::write(&first, format!("{header}\n")).unwrap();
        std::fs::write(&copy, format!("{header}\n")).unwrap();
        let open = manager
            .create(
                workspace.path().to_str().unwrap(),
                Some(first.to_string_lossy().into_owned()),
                None,
            )
            .unwrap();
        wait_status(&open, Status::Idle).await;
        let error = manager
            .create(
                workspace.path().to_str().unwrap(),
                Some(copy.to_string_lossy().into_owned()),
                None,
            )
            .err()
            .expect("a second owner is refused");
        assert_eq!(error.code, "session-open-elsewhere");
        // The same file again is the same session, not a conflict.
        let again = manager
            .create(
                workspace.path().to_str().unwrap(),
                Some(first.to_string_lossy().into_owned()),
                None,
            )
            .unwrap();
        assert_eq!(again.id, open.id);
        manager.stop_all();
    }

    #[tokio::test]
    async fn two_new_sessions_in_a_row_both_get_a_started_runtime() {
        let (manager, _home, workspace) = manager(50);
        let pool = manager.enable_warm_runtime().expect("warm pool");
        let folder = std::fs::canonicalize(workspace.path()).unwrap();
        pool.aim(&folder);
        // The first is ready, then the spare starts and becomes ready. Aimed at a folder the
        // pool keeps filling up to its capacity, and a fast runtime can pass two between two
        // polls, so the test waits for at least two rather than for exactly two.
        let warm =
            |pool: &crate::runtime::warm::WarmPool| pool.status()["warm"].as_u64().unwrap_or(0);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !(warm(&pool) >= 2 && pool.status()["state"] == "ready") && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(warm(&pool) >= 2, "{}", pool.status());
        let first = manager
            .create_pending(workspace.path().to_str().unwrap(), None, Some("a".into()))
            .unwrap();
        first.attach_early();
        let second = manager
            .create_pending(workspace.path().to_str().unwrap(), None, Some("b".into()))
            .unwrap();
        second.attach_early();
        assert_ne!(first.runtime_pid(), second.runtime_pid());
        wait_model_state(&first, "ready").await;
        wait_model_state(&second, "ready").await;
        first.send("one", "hello").unwrap();
        second.send("two", "hello").unwrap();
        wait_status(&first, Status::Idle).await;
        wait_status(&second, Status::Idle).await;
        manager.stop_all();
    }

    #[tokio::test]
    async fn attach_history_waits_for_the_starting_runtime() {
        let (manager, _home, workspace) = manager(50);
        let path = workspace.path().join("attached.jsonl");
        let session = manager
            .create(
                workspace.path().to_str().unwrap(),
                Some(path.to_string_lossy().into_owned()),
                None,
            )
            .unwrap();
        // Attach returns before the runtime handshake; get_messages must wait instead
        // of surfacing "runtime not ready" to the client.
        let history = session
            .request(json!({ "type": "get_messages" }), Duration::from_secs(5))
            .await
            .expect("history after attach");
        assert!(history["messages"].is_array(), "{history}");
    }

    #[tokio::test]
    async fn pending_history_is_empty_without_a_runtime() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        let history = session
            .request(json!({ "type": "get_messages" }), Duration::from_secs(1))
            .await
            .expect("pending history");
        assert_eq!(history["messages"].as_array().unwrap().len(), 0);
        assert!(session.runtime_pid().is_none());
    }

    #[tokio::test]
    async fn history_preview_is_served_at_the_new_path() {
        let (manager, _home, _workspace) = manager(50);
        let directory = manager.runtime_home().join("state").join("sessions");
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("preview.jsonl");
        std::fs::write(
            &file,
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"hello\"}]}}\n",
        )
        .unwrap();
        let path = file.to_string_lossy().replace('\\', "/");
        let encoded =
            percent_encoding::utf8_percent_encode(&path, percent_encoding::NON_ALPHANUMERIC)
                .to_string();
        let app = app(manager);
        let response = call(
            app,
            request(
                Method::GET,
                &format!("/v1/sessions/history?sessionPath={encoded}"),
            )
            .body(Body::empty())
            .unwrap(),
        )
        .await;
        assert_eq!(response.0, StatusCode::OK, "{}", response.2);
        let body: Value = serde_json::from_str(&response.2).unwrap();
        assert_eq!(body["messages"][0]["role"], "user");
    }

    /// What a client does before sending: wait until the runtime reports a model.
    async fn wait_model_state(session: &crate::session::Session, expected: &str) {
        for _ in 0..200 {
            if session.summary()["model"]["state"] == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!(
            "model was {}, expected {expected}",
            session.summary()["model"]
        );
    }

    async fn wait_status(session: &crate::session::Session, expected: Status) {
        for _ in 0..100 {
            if session.status() == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("status was {:?}, expected {:?}", session.status(), expected);
    }

    fn sse_event(block: &str) -> Option<(String, Value)> {
        let mut event = String::new();
        let mut data = String::new();
        for line in block.lines() {
            if let Some(value) = line.strip_prefix("event:") {
                event = value.trim().to_string();
            } else if let Some(value) = line.strip_prefix("data:") {
                data.push_str(value.trim());
            }
        }
        if event.is_empty() || data.is_empty() {
            return None;
        }
        Some((event, serde_json::from_str(&data).ok()?))
    }

    async fn read_sse(response: Response, tx: mpsc::UnboundedSender<(String, Value)>) {
        let mut body = response.into_body();
        let mut buffer = String::new();
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(10), body.frame()).await;
            let Ok(Some(Ok(frame))) = frame else { break };
            let Some(data) = frame.data_ref() else {
                continue;
            };
            buffer.push_str(&String::from_utf8_lossy(data));
            while let Some(index) = buffer.find("\n\n") {
                let block: String = buffer.drain(..index + 2).collect();
                if let Some(event) = sse_event(&block) {
                    if tx.send(event).is_err() {
                        return;
                    }
                }
            }
        }
    }

    async fn subscribe(
        app: Router,
        session_id: &str,
    ) -> (
        mpsc::UnboundedReceiver<(String, Value)>,
        tokio::task::JoinHandle<()>,
    ) {
        let response = app
            .oneshot(
                request(
                    Method::GET,
                    &format!("/v1/sessions/{session_id}/events?clientId=test"),
                )
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/event-stream"));
        let (tx, rx) = mpsc::unbounded_channel();
        (rx, tokio::spawn(read_sse(response, tx)))
    }

    async fn subscribe_after(
        app: Router,
        session_id: &str,
        last_event_id: Option<u64>,
    ) -> (
        mpsc::UnboundedReceiver<(String, Value)>,
        tokio::task::JoinHandle<()>,
    ) {
        let mut builder = request(
            Method::GET,
            &format!("/v1/sessions/{session_id}/events?clientId=test"),
        );
        if let Some(id) = last_event_id {
            builder = builder.header("last-event-id", id.to_string());
        }
        let response = app
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let (tx, rx) = mpsc::unbounded_channel();
        (rx, tokio::spawn(read_sse(response, tx)))
    }
    async fn next_event(rx: &mut mpsc::UnboundedReceiver<(String, Value)>, name: &str) -> Value {
        for _ in 0..100 {
            let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {name}"))
                .expect("stream closed");
            if event.0 == name {
                return event.1;
            }
        }
        panic!("no {name} event");
    }

    fn manager_with_ui(
        method: &str,
        timeout_ms: Option<u64>,
    ) -> (Arc<SessionManager>, tempfile::TempDir, tempfile::TempDir) {
        let mut spec = RuntimeSpec::node_script(&fixture());
        spec.env
            .push(("FAKE_RUNTIME_UI".to_string(), method.to_string()));
        if let Some(timeout_ms) = timeout_ms {
            spec.env.push((
                "FAKE_RUNTIME_UI_TIMEOUT_MS".to_string(),
                timeout_ms.to_string(),
            ));
        }
        manager_with_spec(spec, 100)
    }

    async fn subscribe_as(
        app: Router,
        session_id: &str,
        client_id: &str,
        capabilities: &str,
    ) -> (
        mpsc::UnboundedReceiver<(String, Value)>,
        tokio::task::JoinHandle<()>,
    ) {
        let response = app
            .oneshot(
                request(
                    Method::GET,
                    &format!(
                        "/v1/sessions/{session_id}/events?clientId={client_id}&capabilities={capabilities}"
                    ),
                )
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let (tx, rx) = mpsc::unbounded_channel();
        (rx, tokio::spawn(read_sse(response, tx)))
    }

    async fn post_json(app: Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let response = call(
            app,
            request(Method::POST, uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await;
        (
            response.0,
            serde_json::from_str(&response.2).unwrap_or(Value::Null),
        )
    }

    async fn session_info(app: &Router, session_id: &str) -> Value {
        let response = call(
            app.clone(),
            request(Method::GET, &format!("/v1/sessions/{session_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(response.0, StatusCode::OK);
        serde_json::from_str(&response.2).unwrap()
    }
    async fn text_until_done(rx: &mut mpsc::UnboundedReceiver<(String, Value)>) -> String {
        let mut text = String::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("timed out waiting for done")
                .expect("stream closed");
            match event.0.as_str() {
                "message.delta" => text.push_str(event.1["text"].as_str().unwrap()),
                "message.done" => return text,
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn pi_rpc_create_send_stream_and_detach() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let app = app(manager.clone());
        let (mut rx, reader) = subscribe(app.clone(), &session.id).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        session.send("client-1", "hello").unwrap();
        let mut deltas = String::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            match event.0.as_str() {
                "message.delta" => deltas.push_str(event.1["text"].as_str().unwrap()),
                "message.done" => assert_eq!(event.1["stopReason"], "stop"),
                "turn.end" => {
                    assert_eq!(event.1["status"], "completed");
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(deltas, "hello");
        reader.abort();

        // The session view says how the run ended (#214).
        assert_eq!(session.summary()["lastRun"]["outcome"], json!("completed"));

        assert_ne!(session.status(), Status::Stopped);
        session.send("client-2", "again").unwrap();
        wait_status(&session, Status::Idle).await;
        assert_eq!(session.status(), Status::Idle);
    }

    #[tokio::test]
    async fn replay_returns_events_and_gap_returns_snapshot() {
        let (manager, _home, workspace) = manager(2);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("client-1", "abcdefgh").unwrap();
        wait_status(&session, Status::Idle).await;
        let cursor = session.cursor();

        let (snapshot, snapshot_cursor) = session.events_after(0);
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].event, "session.snapshot");
        assert_eq!(snapshot[0].id, snapshot_cursor);

        let (replay, _) = session.events_after(cursor - 1);
        assert!(!replay.is_empty());
        assert!(replay.iter().all(|event| event.id > cursor - 1));

        let (gap, gap_cursor) = session.events_after(1);
        assert_eq!(gap.len(), 1);
        assert_eq!(gap[0].event, "session.snapshot");
        assert_eq!(gap[0].id, gap_cursor);
    }

    #[tokio::test]
    async fn events_require_auth_and_client_id() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let app = app(manager);
        let path = format!("/v1/sessions/{}/events?clientId=test", session.id);
        let no_auth = Request::builder()
            .uri(&path)
            .header(header::HOST, "127.0.0.1:40123")
            .body(Body::empty())
            .unwrap();
        assert_eq!(call(app.clone(), no_auth).await.0, StatusCode::UNAUTHORIZED);

        let no_client = request(Method::GET, &format!("/v1/sessions/{}/events", session.id))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            call(app.clone(), no_client).await.0,
            StatusCode::BAD_REQUEST
        );

        let (mut rx, reader) = subscribe(app, &session.id).await;
        let event = next_event(&mut rx, "session.snapshot").await;
        assert_eq!(event["sessionId"], session.id);
        reader.abort();
    }

    #[tokio::test]
    async fn interrupt_ends_the_turn_as_interrupted() {
        let (manager, _home, workspace) = manager(100);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let app = app(manager.clone());
        let (mut rx, reader) = subscribe(app, &session.id).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        session.send("client-1", &"x".repeat(200)).unwrap();
        let _ = next_event(&mut rx, "message.delta").await;
        session.interrupt().unwrap();
        let done = next_event(&mut rx, "message.done").await;
        assert_eq!(done["stopReason"], "aborted");
        let end = next_event(&mut rx, "turn.end").await;
        assert_eq!(end["status"], "interrupted");
        assert_eq!(session.summary()["lastRun"]["outcome"], json!("stopped"));
        wait_status(&session, Status::Idle).await;
        reader.abort();
    }

    #[tokio::test]
    async fn a_multi_step_turn_that_used_tools_ends_completed() {
        // #214: a normal turn is completed even when its last visible step was a
        // tool call; the status line must not read that shape as a stop.
        let (manager, _home, workspace) = manager_with_env(50, &[("FAKE_RUNTIME_STEPS", "2")]);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("client-1", "do it").unwrap();
        wait_until(|| session.summary()["lastRun"]["outcome"] == json!("completed")).await;
        assert_eq!(session.summary()["lastRun"]["outcome"], json!("completed"));
        manager.stop_all();
    }

    #[tokio::test]
    async fn a_pre_send_cancel_leaves_a_tombstone() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let tombstone = session.cancel_message("before-host").unwrap();
        assert_eq!(tombstone["status"], "tombstoned");
        let receipt = session.send("before-host", "hello").unwrap();
        assert_eq!(receipt["receipt"], "cancelled");
        let history = session.history(10, None);
        assert_eq!(history["messages"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn a_turn_leaves_timing_lines_without_content() {
        let (manager, home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("timed", "secret words").unwrap();
        wait_status(&session, Status::Idle).await;
        let log = std::fs::read_to_string(home.path().join("logs").join("host.log")).unwrap();
        let marks: Vec<String> = log
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| {
                line["event"] == "timing" && line["fields"]["clientMessageId"] == "timed"
            })
            .map(|line| {
                line["fields"]["mark"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        for expected in [
            "message.accepted",
            "turn.start",
            "message.first_output",
            "turn.end",
        ] {
            assert!(
                marks.iter().any(|mark| mark == expected),
                "{expected} missing from {marks:?}"
            );
        }
        assert!(!log.contains("secret words"), "timing must not log content");
    }

    #[tokio::test]
    async fn content_streams_only_to_the_viewer_and_state_to_everyone() {
        let (manager, _home, workspace) = manager(50);
        let shown = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        let other = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        let _stream = manager.connect_client("window");
        manager.hold("window", &shown.id);
        let event = |session: &str, name: &str| crate::events::HubEvent {
            seq: 1,
            session_id: session.to_string(),
            session_seq: 1,
            event: name.to_string(),
            data: json!({}),
        };
        assert!(!super::withheld(
            &manager,
            Some("window"),
            &event(&shown.id, "message.delta")
        ));
        assert!(super::withheld(
            &manager,
            Some("window"),
            &event(&other.id, "message.delta")
        ));
        assert!(super::withheld(
            &manager,
            Some("window"),
            &event(&other.id, "tool.update")
        ));
        for state in [
            "turn.start",
            "turn.end",
            "session.status",
            "session.updated",
            "message.accepted",
        ] {
            assert!(
                !super::withheld(&manager, Some("window"), &event(&other.id, state)),
                "{state}"
            );
        }
        // A client that never opened a session sees state only; an anonymous stream sees everything.
        let _quiet = manager.connect_client("quiet");
        assert!(super::withheld(
            &manager,
            Some("quiet"),
            &event(&shown.id, "message.delta")
        ));
        assert!(!super::withheld(
            &manager,
            None,
            &event(&other.id, "message.delta")
        ));
        // Viewing another session moves the content with it.
        manager.hold("window", &other.id);
        assert!(super::withheld(
            &manager,
            Some("window"),
            &event(&shown.id, "message.delta")
        ));
        assert!(!super::withheld(
            &manager,
            Some("window"),
            &event(&other.id, "message.delta")
        ));
    }

    #[tokio::test]
    async fn session_operations_have_their_own_routes() {
        let (manager, _home, workspace) = manager(50);
        let path = workspace.path().to_str().unwrap();
        let pending = manager.create_pending(path, None, None).unwrap();
        let session = manager.create(path, None, None).unwrap();
        wait_status(&session, Status::Idle).await;
        let app = app(manager);
        let stats = |id: &str| {
            request(Method::GET, &format!("/v1/sessions/{id}/stats"))
                .body(Body::empty())
                .unwrap()
        };
        let (status, _, body) = call(app.clone(), stats(&pending.id)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("\"stats\":null"), "{body}");
        let (status, _, body) = call(
            app.clone(),
            request(Method::POST, &format!("/v1/sessions/{}/export", session.id))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "outputPath": " " }).to_string()))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status, _, _) = call(
            app,
            request(
                Method::POST,
                &format!("/v1/sessions/{}/command", session.id),
            )
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "type": "get_state" }).to_string()))
            .unwrap(),
        )
        .await;
        assert_ne!(status, StatusCode::OK, "raw runtime commands are gone");
    }

    #[tokio::test]
    async fn only_a_session_with_a_runtime_answers_stats() {
        let (manager, _home, workspace) = manager(50);
        let pending = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        assert!(!pending.has_runtime());
        let started = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&started, Status::Idle).await;
        assert!(started.has_runtime());
    }

    #[tokio::test]
    async fn idempotent_send_and_conflict() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let first = session.send("same", "hello").unwrap();
        wait_status(&session, Status::Idle).await;
        let again = session.send("same", "hello").unwrap();
        assert_eq!(first["messageId"], again["messageId"]);
        let conflict = session.send("same", "different").unwrap_err();
        assert_eq!(conflict.status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn stop_terminates_the_job_tree() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let pid_file = home.path().join("child.pid");
        let mut spec = RuntimeSpec::node_script(&fixture());
        spec.env.push((
            "FAKE_RUNTIME_CHILD_PID_FILE".to_string(),
            pid_file.to_string_lossy().into_owned(),
        ));
        let manager = Arc::new(SessionManager::new(
            Some(spec),
            home.path().to_path_buf(),
            home.path().join("data"),
            None,
            50,
            None,
        ));
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let mut child_pid = None;
        for _ in 0..50 {
            if let Ok(text) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    child_pid = Some(pid);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let child_pid = child_pid.expect("fixture child pid");
        session.stop();
        wait_status(&session, Status::Stopped).await;
        for _ in 0..50 {
            if !pid_running(child_pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("fixture child {child_pid} survived stop");
    }

    fn pid_running(pid: u32) -> bool {
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output();
        output
            .map(|output| String::from_utf8_lossy(&output.stdout).contains(&pid.to_string()))
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn create_attaches_by_session_path() {
        let (manager, _home, workspace) = manager(50);
        let path = workspace.path().to_str().unwrap();
        let first = manager
            .create(path, Some("one.jsonl".to_string()), None)
            .unwrap();
        let second = manager
            .create(path, Some("one.jsonl".to_string()), None)
            .unwrap();
        assert_eq!(first.id, second.id);
        let third = manager
            .create(path, Some("two.jsonl".to_string()), None)
            .unwrap();
        assert_ne!(first.id, third.id);
    }

    #[tokio::test]
    async fn http_stop_marks_the_session_stopped() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let app = app(manager);
        let response = call(
            app,
            request(Method::POST, &format!("/v1/sessions/{}/stop", session.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(response.0, StatusCode::OK);
        assert_eq!(session.status(), Status::Stopped);
    }
    #[tokio::test]
    async fn sse_resumes_from_last_event_id_and_snapshots_on_gap() {
        let (manager, _home, workspace) = manager(2);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("client-1", "abcdef").unwrap();
        wait_status(&session, Status::Idle).await;
        let cursor = session.cursor();

        let app = app(manager.clone());
        let (mut rx, reader) =
            subscribe_after(app.clone(), &session.id, Some(cursor.saturating_sub(1))).await;
        let first = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_ne!(first.0, "session.snapshot");
        reader.abort();

        let (mut rx, reader) = subscribe_after(app, &session.id, Some(1)).await;
        let first = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.0, "session.snapshot");
        reader.abort();
    }
    #[tokio::test]
    async fn http_create_list_get_and_send() {
        let (manager, _home, workspace) = manager(50);
        let app = app(manager.clone());
        let body = json!({ "workspacePath": workspace.path() });
        let response = call(
            app.clone(),
            request(Method::POST, "/v1/sessions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await;
        assert_eq!(response.0, StatusCode::ACCEPTED, "{}", response.2);
        let value: Value = serde_json::from_str(&response.2).unwrap();
        let session_id = value["sessionId"].as_str().unwrap().to_string();
        assert!(response.1.contains_key(header::LOCATION));
        // Send is offered once the runtime reports the model.
        wait_model_state(&manager.get(&session_id).unwrap(), "ready").await;

        let send = call(
            app.clone(),
            request(Method::POST, &format!("/v1/sessions/{session_id}/messages"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "clientMessageId": "http-1", "text": "hello" }).to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(send.0, StatusCode::ACCEPTED, "{}", send.2);

        let list = call(
            app.clone(),
            request(Method::GET, "/v1/sessions")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(list.0, StatusCode::OK);
        assert!(list.2.contains(&session_id));

        let get = call(
            app.clone(),
            request(Method::GET, &format!("/v1/sessions/{session_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(get.0, StatusCode::OK);
        assert!(get.2.contains(&session_id));

        let missing = call(
            app,
            request(Method::GET, "/v1/sessions/nope")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(missing.0, StatusCode::NOT_FOUND);
    }
    #[tokio::test]
    async fn extension_notices_status_and_widgets_reach_clients() {
        let (manager, _home, workspace) = manager_with_ui("notices", None);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let app = app(manager.clone());
        let (mut rx, reader) = subscribe_as(app.clone(), &session.id, "viewer", "view").await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        session.send("client-1", "go").unwrap();
        let notice = next_event(&mut rx, "session.notice").await;
        assert_eq!(notice["level"], "warning");
        assert!(notice["message"]
            .as_str()
            .unwrap()
            .starts_with("Flow control is holding"));
        for _ in 0..50 {
            if session.summary()["widgets"]["flow"].is_array() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let summary = session.summary();
        assert_eq!(summary["statuses"]["flow"], "held 1");
        assert_eq!(summary["widgets"]["flow"], json!(["line a", "line b"]));
        reader.abort();
        let (mut snap_rx, snap_reader) =
            subscribe_as(app.clone(), &session.id, "late", "view").await;
        let snapshot = next_event(&mut snap_rx, "session.snapshot").await;
        assert_eq!(snapshot["statuses"]["flow"], "held 1");
        snap_reader.abort();
    }

    #[tokio::test]
    async fn approval_confirm_decision_resumes_and_duplicate_is_resolved() {
        let (manager, _home, workspace) = manager_with_ui("confirm", None);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let app = app(manager.clone());
        let (mut rx, reader) =
            subscribe_as(app.clone(), &session.id, "answerer", "view,control,prompts").await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        session.send("client-1", "go").unwrap();
        let requested = next_event(&mut rx, "approval.requested").await;
        let approval_id = requested["approvalId"].as_str().unwrap().to_string();
        assert_eq!(requested["options"], json!(["Approve", "Deny"]));
        assert_eq!(requested["turnId"], "m-1");
        assert!(requested["expiresAt"].is_string());

        let (mut snap_rx, snap_reader) =
            subscribe_as(app.clone(), &session.id, "snap", "view").await;
        let snapshot = next_event(&mut snap_rx, "session.snapshot").await;
        assert_eq!(snapshot["pendingApprovals"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["pendingQuestions"].as_array().unwrap().len(), 0);
        snap_reader.abort();
        let info = session_info(&app, &session.id).await;
        assert_eq!(info["pendingApprovalCount"], 1);
        assert_eq!(info["status"], "waiting_approval");
        // The detail shows the turn in progress exactly as the session list does.
        assert_eq!(info["activeTurn"]["turnId"], "m-1");
        assert_eq!(info["activeTurn"]["phase"], "running");
        assert_eq!(info["activeTurn"], session.summary()["activeTurn"]);

        let unauthenticated = call(
            app.clone(),
            Request::builder()
                .method(Method::POST)
                .uri(format!("/v1/approvals/{approval_id}/decision"))
                .header(header::HOST, "127.0.0.1:40123")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "clientId": "answerer", "decision": "Approve" }).to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(unauthenticated.0, StatusCode::UNAUTHORIZED);

        let (status, body) = post_json(
            app.clone(),
            &format!("/v1/approvals/{approval_id}/decision"),
            json!({ "clientId": "answerer", "decision": "Approve" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["state"], "allowed");

        let resolved = next_event(&mut rx, "approval.resolved").await;
        assert_eq!(resolved["approvalId"], approval_id);
        assert_eq!(resolved["state"], "allowed");
        assert_eq!(resolved["answeredBy"], "answerer");
        assert_eq!(text_until_done(&mut rx).await, "approved");
        wait_status(&session, Status::Idle).await;

        let (status, body) = post_json(
            app.clone(),
            &format!("/v1/approvals/{approval_id}/decision"),
            json!({ "clientId": "answerer", "decision": "Deny" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "prompt-resolved");
        assert_eq!(
            session_info(&app, &session.id).await["pendingApprovalCount"],
            0
        );
        reader.abort();
    }

    #[tokio::test]
    async fn a_connected_client_keeps_only_the_session_it_has_open() {
        let (manager, _home, workspace) = manager(50);
        let path = workspace.path().to_str().unwrap();
        let first = manager.create(path, None, Some("first".into())).unwrap();
        let second = manager.create(path, None, Some("second".into())).unwrap();
        wait_status(&first, Status::Idle).await;
        wait_status(&second, Status::Idle).await;

        let stream = manager.connect_client("desktop");
        manager.hold("desktop", &first.id);
        manager.hold("desktop", &second.id);
        manager.reap_idle(IdleLimits::all(Duration::ZERO));
        assert!(
            manager.get(&first.id).is_none(),
            "a session the client left is reaped"
        );
        assert!(
            manager.get(&second.id).is_some(),
            "the open session is kept"
        );

        drop(stream);
        let reconnected = manager.connect_client("desktop");
        manager.reap_idle(IdleLimits::all(Duration::ZERO));
        assert!(
            manager.get(&second.id).is_some(),
            "a reconnected stream keeps its hold"
        );

        drop(reconnected);
        manager.reap_idle(IdleLimits::all(Duration::ZERO));
        assert!(
            manager.get(&second.id).is_none(),
            "a closed stream holds nothing"
        );
    }

    #[tokio::test]
    async fn the_session_a_client_shows_survives_its_stream_dropping_for_the_idle_timeout() {
        // Issue #111: a sleeping machine drops the window's event stream. At resume
        // the reaper runs before the stream reconnects; the session in view must
        // still be there when it does.
        let (manager, _home, workspace) = manager(50);
        let path = workspace.path().to_str().unwrap();
        let shown = manager.create(path, None, Some("shown".into())).unwrap();
        let left = manager.create(path, None, Some("left".into())).unwrap();
        wait_status(&shown, Status::Idle).await;
        wait_status(&left, Status::Idle).await;
        let stream = manager.connect_client("desktop");
        manager.hold("desktop", &shown.id);
        drop(stream);

        let limits = IdleLimits {
            idle: Duration::ZERO,
            pending: Duration::ZERO,
            released_hold: Duration::from_secs(3600),
        };
        manager.reap_idle(limits);
        assert!(
            manager.get(&shown.id).is_some(),
            "the shown session is kept while its client reconnects"
        );
        assert!(
            manager.get(&left.id).is_none(),
            "other idle sessions are still reaped"
        );

        // The reconnected client keeps it as before.
        let _reconnected = manager.connect_client("desktop");
        manager.reap_idle(IdleLimits::all(Duration::ZERO));
        assert!(manager.get(&shown.id).is_some());
    }

    #[tokio::test]
    async fn a_client_that_never_comes_back_releases_its_session_after_the_hold() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let stream = manager.connect_client("desktop");
        manager.hold("desktop", &session.id);
        drop(stream);
        tokio::time::sleep(Duration::from_millis(60)).await;
        manager.reap_idle(IdleLimits {
            idle: Duration::ZERO,
            pending: Duration::ZERO,
            released_hold: Duration::from_millis(50),
        });
        assert!(manager.get(&session.id).is_none());
        assert_eq!(session.status(), Status::Stopped);
    }

    #[tokio::test]
    async fn an_untouched_new_session_in_view_survives_a_dropped_stream() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        let stream = manager.connect_client("desktop");
        manager.hold("desktop", &session.id);
        drop(stream);
        manager.reap_idle(IdleLimits {
            idle: Duration::ZERO,
            pending: Duration::ZERO,
            released_hold: Duration::from_secs(3600),
        });
        assert!(manager.get(&session.id).is_some());
    }

    #[tokio::test]
    async fn a_new_session_the_client_has_open_is_kept_before_its_first_message() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create_pending(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        let _stream = manager.connect_client("desktop");
        manager.hold("desktop", &session.id);
        manager.reap_idle(IdleLimits::all(Duration::ZERO));
        assert!(manager.get(&session.id).is_some());
    }

    #[tokio::test]
    async fn a_client_without_a_stream_holds_nothing() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        manager.hold("desktop", &session.id);
        manager.reap_idle(IdleLimits::all(Duration::ZERO));
        assert!(manager.get(&session.id).is_none());
    }

    #[tokio::test]
    async fn global_stream_client_can_answer_approvals() {
        let (manager, _home, workspace) = manager_with_ui("confirm", None);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let app = app(manager.clone());
        let response = app
            .clone()
            .oneshot(
                request(
                    Method::GET,
                    "/v1/events?clientId=global-ui&capabilities=view,control,prompts",
                )
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let (tx, _rx) = mpsc::unbounded_channel();
        let reader = tokio::spawn(read_sse(response, tx));
        tokio::time::sleep(Duration::from_millis(100)).await;

        session.send("client-1", "go").unwrap();
        let mut approval_id = String::new();
        for _ in 0..100 {
            let summary = session.summary();
            if let Some(id) = summary["pendingApprovals"][0]["approvalId"].as_str() {
                approval_id = id.to_string();
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            !approval_id.is_empty(),
            "summary carries the pending approval"
        );

        let (status, _) = post_json(
            app.clone(),
            &format!("/v1/approvals/{approval_id}/decision"),
            json!({ "clientId": "never-connected", "decision": "Approve" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, body) = post_json(
            app.clone(),
            &format!("/v1/approvals/{approval_id}/decision"),
            json!({ "clientId": "global-ui", "decision": "Approve" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["state"], "allowed");
        wait_status(&session, Status::Idle).await;
        assert_eq!(session.summary()["pendingApprovals"], json!([]));
        reader.abort();
    }

    #[tokio::test]
    async fn select_question_answer_resumes_and_duplicate_is_resolved() {
        let (manager, _home, workspace) = manager_with_ui("select", None);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let app = app(manager.clone());
        let (mut rx, reader) =
            subscribe_as(app.clone(), &session.id, "answerer", "view,control,prompts").await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        session.send("client-1", "go").unwrap();
        let requested = next_event(&mut rx, "question.requested").await;
        let question_id = requested["questionId"].as_str().unwrap().to_string();
        let item = &requested["questions"][0];
        assert_eq!(item["id"], "q1");
        assert_eq!(item["options"], json!(["A", "B"]));
        assert_eq!(info_status(&app, &session.id).await, "waiting_question");
        assert_eq!(
            session_info(&app, &session.id).await["pendingQuestionCount"],
            1
        );

        let (status, body) = post_json(
            app.clone(),
            &format!("/v1/questions/{question_id}/answer"),
            json!({ "clientId": "answerer", "answers": { "q1": "B" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["state"], "answered");
        let answered = next_event(&mut rx, "question.answered").await;
        assert_eq!(answered["questionId"], question_id);
        assert_eq!(answered["answers"]["q1"], "B");
        assert_eq!(text_until_done(&mut rx).await, "B");

        let (status, body) = post_json(
            app,
            &format!("/v1/questions/{question_id}/answer"),
            json!({ "clientId": "answerer", "answers": { "q1": "A" } }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "prompt-resolved");
        reader.abort();
    }

    #[tokio::test]
    async fn input_and_editor_questions_map_to_questions() {
        for (method, answer) in [("input", "typed"), ("editor", "edited")] {
            let (manager, _home, workspace) = manager_with_ui(method, None);
            let session = manager
                .create(workspace.path().to_str().unwrap(), None, None)
                .unwrap();
            wait_status(&session, Status::Idle).await;
            let app = app(manager.clone());
            let (mut rx, reader) =
                subscribe_as(app.clone(), &session.id, "answerer", "view,control,prompts").await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            session.send("client-1", "go").unwrap();
            let requested = next_event(&mut rx, "question.requested").await;
            let question_id = requested["questionId"].as_str().unwrap().to_string();
            assert_eq!(
                requested["questions"][0]["header"]
                    .as_str()
                    .unwrap()
                    .is_empty(),
                false
            );
            let (status, body) = post_json(
                app,
                &format!("/v1/questions/{question_id}/answer"),
                json!({ "clientId": "answerer", "answers": { "q1": answer } }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{method}: {body}");
            assert_eq!(text_until_done(&mut rx).await, answer);
            reader.abort();
        }
    }

    #[tokio::test]
    async fn prompt_answer_requires_prompts_capability() {
        let (manager, _home, workspace) = manager_with_ui("confirm", None);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let app = app(manager.clone());
        let (mut rx, reader) =
            subscribe_as(app.clone(), &session.id, "viewer", "view,control").await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        session.send("client-1", "go").unwrap();
        let requested = next_event(&mut rx, "approval.requested").await;
        let approval_id = requested["approvalId"].as_str().unwrap().to_string();

        let (status, body) = post_json(
            app.clone(),
            &format!("/v1/approvals/{approval_id}/decision"),
            json!({ "clientId": "viewer", "decision": "Approve" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "prompt-forbidden");
        assert_eq!(info_count(&app, &session.id).await, 1);

        let (mut answer_rx, answer_reader) =
            subscribe_as(app.clone(), &session.id, "answerer", "view,control,prompts").await;
        let (status, _) = post_json(
            app,
            &format!("/v1/approvals/{approval_id}/decision"),
            json!({ "clientId": "answerer", "decision": "Approve" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let _ = next_event(&mut answer_rx, "approval.resolved").await;
        answer_reader.abort();
        reader.abort();
    }

    #[tokio::test]
    async fn expired_prompts_resolve_and_reject_late_answers() {
        let (manager, _home, workspace) = manager_with_ui("confirm", Some(200));
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let app = app(manager.clone());
        let (mut rx, reader) =
            subscribe_as(app.clone(), &session.id, "answerer", "view,control,prompts").await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        session.send("client-1", "go").unwrap();
        let requested = next_event(&mut rx, "approval.requested").await;
        let approval_id = requested["approvalId"].as_str().unwrap().to_string();
        let resolved = next_event(&mut rx, "approval.resolved").await;
        assert_eq!(resolved["state"], "expired");
        assert_eq!(resolved["decision"], "expired");
        let (status, body) = post_json(
            app.clone(),
            &format!("/v1/approvals/{approval_id}/decision"),
            json!({ "clientId": "answerer", "decision": "Approve" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "prompt-expired");
        assert_eq!(info_count(&app, &session.id).await, 0);
        reader.abort();
    }

    #[tokio::test]
    async fn question_expiry_emits_cancelled() {
        let (manager, _home, workspace) = manager_with_ui("select", Some(200));
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let app = app(manager.clone());
        let (mut rx, reader) =
            subscribe_as(app.clone(), &session.id, "answerer", "view,control,prompts").await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        session.send("client-1", "go").unwrap();
        let requested = next_event(&mut rx, "question.requested").await;
        let question_id = requested["questionId"].as_str().unwrap().to_string();
        let cancelled = next_event(&mut rx, "question.cancelled").await;
        assert_eq!(cancelled["reason"], "expired");
        let (status, body) = post_json(
            app,
            &format!("/v1/questions/{question_id}/answer"),
            json!({ "clientId": "answerer", "answers": { "q1": "A" } }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "prompt-expired");
        reader.abort();
    }

    #[tokio::test]
    async fn noninteractive_ui_methods_are_ignored() {
        let (manager, _home, workspace) = manager_with_ui("noise", None);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let app = app(manager.clone());
        let (mut rx, reader) = subscribe_as(app.clone(), &session.id, "viewer", "view").await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        session.send("client-1", "hi").unwrap();
        let mut saw_prompt = false;
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            if event.0.starts_with("approval.") || event.0.starts_with("question.") {
                saw_prompt = true;
            }
            if event.0 == "message.done" {
                break;
            }
        }
        assert!(!saw_prompt);
        assert_eq!(info_count(&app, &session.id).await, 0);
        reader.abort();
    }

    async fn info_status(app: &Router, session_id: &str) -> String {
        session_info(app, session_id).await["status"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn info_count(app: &Router, session_id: &str) -> u64 {
        session_info(app, session_id).await["pendingApprovalCount"]
            .as_u64()
            .unwrap()
            + session_info(app, session_id).await["pendingQuestionCount"]
                .as_u64()
                .unwrap()
    }

    #[tokio::test]
    async fn command_models_thinking_and_state_are_available() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;

        let models = session
            .request(
                json!({ "type": "get_available_models" }),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(models["models"].as_array().unwrap().len(), 2);

        let levels = session
            .request(
                json!({ "type": "get_available_thinking_levels" }),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(levels["levels"], json!(["off", "low", "high"]));

        let state = session
            .request(json!({ "type": "get_state" }), Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(state["model"]["id"], "model");
        assert_eq!(state["thinkingLevel"], "off");
    }

    #[tokio::test]
    async fn the_summary_reports_time_to_first_output() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        assert_eq!(session.summary()["firstOutput"]["turns"], 0);
        assert!(session.summary()["firstOutput"]["avgMs"].is_null());
        session.send("ttft", "hello").unwrap();
        wait_status(&session, Status::Idle).await;
        let first = &session.summary()["firstOutput"];
        assert_eq!(first["turns"], 1, "{first}");
        assert!(first["avgMs"].as_u64().is_some(), "{first}");
    }

    #[tokio::test]
    async fn assistant_history_records_model_and_provider() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session.send("model-history", "hello").unwrap();
        wait_status(&session, Status::Idle).await;

        let history = session.history(10, None);
        let assistant = history["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "assistant")
            .unwrap();
        assert_eq!(assistant["model"], "fixture-model");
        assert_eq!(assistant["provider"], "fixture");
    }

    #[tokio::test]
    async fn attachments_are_stored_and_history_has_no_base64() {
        let (manager, _home, workspace) = manager(50);
        let session = manager
            .create(workspace.path().to_str().unwrap(), None, None)
            .unwrap();
        wait_status(&session, Status::Idle).await;
        session
            .send_with_client(
                "attachment-1",
                "image",
                None,
                &[Attachment {
                    name: "pixel.png".into(),
                    mime_type: "image/png".into(),
                    data: "AAEC".into(),
                }],
            )
            .unwrap();
        wait_status(&session, Status::Idle).await;

        let history = session.history(10, None);
        let user = history["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "user")
            .unwrap();
        let attachment = &user["attachments"][0];
        assert!(attachment.get("data").is_none());
        assert_eq!(attachment["mimeType"], "image/png");
        // Where the host keeps the file is not part of history (web clients read it).
        assert!(attachment.get("path").is_none(), "{attachment}");
        assert!(
            !history.to_string().contains("attachments\\att-")
                && !history.to_string().contains("attachments/att-"),
            "{history}"
        );
        let id = attachment["id"].as_str().unwrap();
        assert_eq!(
            session.attachment(id).unwrap(),
            ("image/png".to_string(), "AAEC".to_string())
        );
    }

    /// Issue #119: a message's images stay in the transcript a client rebuilds
    /// from host history, for a live session and for one read from its saved file.
    #[tokio::test]
    async fn history_images_are_served_by_id_live_and_from_the_saved_file() {
        let (manager, _home, workspace) = manager(50);
        let header = json!({ "type": "session", "version": 3, "id": "saved-images", "timestamp": "2026-01-01T00:00:00Z", "cwd": workspace.path().to_string_lossy() });
        let with_text = json!({ "type": "message", "id": "m1", "parentId": null, "timestamp": "2026-01-01T00:00:01Z", "message": { "role": "user", "content": [
            { "type": "text", "text": "what is in this picture?" },
            { "type": "image", "mimeType": "image/webp", "data": "UklGRg==" },
        ] } });
        let reply = json!({ "type": "message", "id": "m2", "parentId": "m1", "timestamp": "2026-01-01T00:00:02Z", "message": { "role": "assistant", "content": [{ "type": "text", "text": "A cat." }] } });
        let image_only = json!({ "type": "message", "id": "m3", "parentId": "m2", "timestamp": "2026-01-01T00:00:03Z", "message": { "role": "user", "content": [
            { "type": "image", "mimeType": "image/png", "data": "AAEC" },
        ] } });
        let file = workspace.path().join("saved.jsonl");
        std::fs::write(
            &file,
            format!("{header}\n{with_text}\n{reply}\n{image_only}\n"),
        )
        .unwrap();
        let session = manager
            .create(
                workspace.path().to_str().unwrap(),
                Some(file.to_string_lossy().into_owned()),
                None,
            )
            .unwrap();
        wait_status(&session, Status::Idle).await;

        let users = |history: &Value| -> Vec<Value> {
            let mut rows: Vec<Value> = history["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["kind"] == "user")
                .cloned()
                .collect();
            rows.reverse();
            rows
        };
        let history = session.history(50, None);
        let saved = users(&history);
        assert_eq!(saved.len(), 2, "the image-only message is kept: {history}");
        assert_eq!(saved[0]["text"], "what is in this picture?");
        assert_eq!(saved[0]["attachments"][0]["mimeType"], "image/webp");
        assert_eq!(saved[0]["attachments"][0]["bytes"], 4);
        assert_eq!(saved[1]["text"], "");
        assert_eq!(saved[1]["attachments"][0]["mimeType"], "image/png");
        assert!(
            !history.to_string().contains("UklGRg=="),
            "history carries no image data: {history}"
        );

        // A message sent now, with an image, next to those from the file.
        session
            .send_with_client(
                "live-image",
                "and this one?",
                None,
                &[Attachment {
                    name: "pixel.gif".into(),
                    mime_type: "image/gif".into(),
                    data: "R0lG".into(),
                }],
            )
            .unwrap();
        wait_status(&session, Status::Idle).await;
        let live = users(&session.history(50, None));
        assert_eq!(live.len(), 3, "{live:?}");

        let app = app(manager.clone());
        let fetch = |id: &str| {
            let app = app.clone();
            let path = format!("/v1/sessions/{}/attachments/{}", session.id, id);
            async move {
                call(
                    app,
                    request(Method::GET, &path).body(Body::empty()).unwrap(),
                )
                .await
            }
        };
        for (row, mime_type, data) in [
            (&saved[0], "image/webp", "UklGRg=="),
            (&saved[1], "image/png", "AAEC"),
            (&live[2], "image/gif", "R0lG"),
        ] {
            let id = row["attachments"][0]["id"].as_str().unwrap();
            let (status, _, body) = fetch(id).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let body: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["mimeType"], mime_type);
            assert_eq!(body["data"], data);
        }
        let (status, _, body) = fetch("att-unknown").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // The file read again (as on reload): same ids, still served.
        session.open_saved_history();
        let again = users(&session.history(50, None));
        assert_eq!(
            again[0]["attachments"][0]["id"],
            saved[0]["attachments"][0]["id"]
        );
        let (status, _, _) = fetch(saved[1]["attachments"][0]["id"].as_str().unwrap()).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn reload_current_session_is_accepted_and_other_paths_are_rejected() {
        let (manager, home, workspace) = manager(50);
        let directory = home.path().join("data").join("state").join("sessions");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("reload.jsonl");
        std::fs::write(
            &path,
            format!(
                "{}\n{}\n",
                json!({ "type": "session", "version": 3, "id": "reload", "cwd": workspace.path() }),
                json!({ "type": "message", "message": { "role": "user", "content": "old" } })
            ),
        )
        .unwrap();
        let session = manager
            .create(
                workspace.path().to_str().unwrap(),
                Some(path.to_string_lossy().into_owned()),
                None,
            )
            .unwrap();
        wait_status(&session, Status::Idle).await;

        let result = session
            .request(
                json!({ "type": "switch_session", "sessionPath": path }),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(result["cancelled"], false);

        let other = directory.join("other.jsonl");
        std::fs::write(&other, "{}\n").unwrap();
        let error = session
            .request(
                json!({ "type": "switch_session", "sessionPath": other }),
                Duration::from_secs(5),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, "invalid-request");
    }

    #[test]
    fn pins_saved_by_the_app_before_the_host_still_apply_and_keep_their_key() {
        let (manager, home, _workspace) = manager(50);
        let state = home.path().join("data").join("state");
        let directory = state.join("sessions");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("pinned.jsonl");
        std::fs::write(
            &path,
            format!(
                "{}\n",
                json!({ "type": "session", "version": 3, "id": "p", "cwd": "C:/work" })
            ),
        )
        .unwrap();
        let canonical = path.canonicalize().unwrap().to_string_lossy().into_owned();
        // The app (1.0.x, still on the stable channel) keys entries by
        // `fs::canonicalize`, which on Windows starts with `\\?\`.
        let legacy = format!("\\\\?\\{}", canonical.trim_start_matches("\\\\?\\"));
        std::fs::write(
            state.join("session-preferences.json"),
            json!({ legacy.clone(): { "pinned": true, "archived": false, "title": "Kept" } })
                .to_string(),
        )
        .unwrap();
        let updated = manager
            .update_session(&canonical, None, Some(true), None)
            .unwrap();
        assert_eq!(updated["pinned"], true, "{updated}");
        assert_eq!(updated["title"], "Kept", "{updated}");
        let stored: Value =
            serde_json::from_slice(&std::fs::read(state.join("session-preferences.json")).unwrap())
                .unwrap();
        let keys: Vec<&String> = stored.as_object().unwrap().keys().collect();
        assert_eq!(keys, vec![&legacy], "{stored}");
        assert_eq!(stored[&legacy]["archived"], true, "{stored}");
    }

    #[test]
    fn flow_reports_filter_hidden_and_keep_displayed_reports() {
        let (manager, home, _workspace) = manager(50);
        let directory = home.path().join("data").join("state").join("sessions");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("flow.jsonl");
        std::fs::write(
            &path,
            format!(
                "{}\n{}\n{}\n",
                json!({ "type": "session", "version": 3, "id": "flow", "cwd": "C:/work" }),
                json!({
                    "type": "custom_message",
                    "customType": "jouzu-flow",
                    "display": true,
                    "content": [{ "type": "text", "text": "{\"kind\":\"work\",\"content\":\"Continue\"}" }]
                }),
                json!({
                    "type": "custom_message",
                    "customType": "jouzu-flow",
                    "display": false,
                    "content": [{ "type": "text", "text": "{\"kind\":\"hidden\"}" }]
                })
            ),
        )
        .unwrap();
        let reports = manager.flow_reports(path.to_str().unwrap()).unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0]["kind"], "work");
    }
}
