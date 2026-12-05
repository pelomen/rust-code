//! rust-code-server library: the OpenCode-compatible HTTP surface in pure Rust.
//!
//! `build_router` + `new_state` are consumed by the standalone binary and embedded
//! in-process by `packages/rust-desktop`, so no Node/Bun sidecar is ever spawned.

pub mod basic;
pub mod runtime;
pub mod tools;

use axum::{
    extract::{Path as AxPath, Query, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{get, patch, post},
    Json, Router,
};
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD};
use base64::Engine as _;
use rust_code_core::{
    catalog,
    db::{Db, SessionFilter},
    oauth::OauthManager,
    DbHandle, EventSink,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::{convert::Infallible, net::SocketAddr, time::Duration};
use tokio::sync::{broadcast, Mutex, Notify};

pub const VERSION: &str = "2.3.0";

#[derive(Clone)]
pub struct AppState {
    pub db: DbHandle,
    pub events: broadcast::Sender<Value>,
    pub oauth: OauthManager,
    pub directory: String,
    pub tmp: String,
    pub url: String,
    pub password: Option<String>,
    pub http: reqwest::Client,
    /// Sessions with an in-flight agent execution, keyed by session id.
    pub runs: Arc<Mutex<HashMap<String, runtime::RunEntry>>>,
    pub turn_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    /// Notified whenever a session leaves `runs`, to serve `POST /wait`.
    pub done: Arc<Notify>,
}

impl AppState {
    pub fn emit_at(&self, directory: &str, event_type: &str, data: Value) {
        let payload = rust_code_core::event_payload(event_type, data, Some(directory));
        let _ = self.events.send(payload);
    }

    pub fn emit(&self, event_type: &str, data: Value) {
        self.emit_at(&self.directory, event_type, data);
    }

    pub fn location_ref(&self, query: &HashMap<String, String>) -> String {
        query
            .get("location[directory]")
            .or_else(|| query.get("directory"))
            .filter(|d| !d.is_empty())
            .cloned()
            .unwrap_or_else(|| self.directory.clone())
    }

    pub fn envelope(&self, query: &HashMap<String, String>, data: Value) -> Json<Value> {
        Json(json!({
            "location": { "directory": self.location_ref(query) },
            "data": data,
        }))
    }

    pub async fn credentials(&self) -> Vec<Value> {
        let db = self.db.lock().await;
        db.credentials_all().unwrap_or_default()
    }
}

pub fn new_state(
    db: DbHandle,
    oauth: OauthManager,
    events: broadcast::Sender<Value>,
    directory: String,
    tmp: String,
    url: String,
    password: Option<String>,
) -> Arc<AppState> {
    Arc::new(AppState {
        db,
        events,
        oauth,
        directory,
        tmp,
        url,
        password,
        http: reqwest::Client::new(),
        runs: Arc::new(Mutex::new(HashMap::new())),
        turn_locks: Arc::new(Mutex::new(HashMap::new())),
        done: Arc::new(Notify::new()),
    })
}

/// Opens the profile DB and wires the event bus + OAuth manager; the common bootstrap
/// for both the CLI server and the desktop embedding.
pub fn bootstrap(directory: String, tmp: String, url: String, password: Option<String>) -> anyhow::Result<Arc<AppState>> {
    let db = Db::open_profile()?;
    let db_handle: DbHandle = Arc::new(Mutex::new(db));
    let (events, _) = broadcast::channel(1024);
    let sink: EventSink = {
        let events = events.clone();
        Arc::new(move |payload: Value| {
            let _ = events.send(payload);
        })
    };
    let oauth = OauthManager::new(db_handle.clone(), sink);
    Ok(new_state(db_handle, oauth, events, directory, tmp, url, password))
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/info", get(info))
        .route("/api/location", get(location_get))
        .route("/api/location/reload", post(location_reload))
        .route("/api/project", get(project_list))
        .route("/api/provider", get(provider_list))
        .route("/api/provider/{providerID}", get(provider_get))
        .route("/api/model", get(model_list))
        .route("/api/model/default", get(model_default))
        .route("/api/integration", get(integration_list))
        .route("/api/integration/{integrationID}", get(integration_get))
        .route("/api/integration/{integrationID}/connect/oauth", post(integration_oauth_connect))
        .route("/api/integration/{integrationID}/connect/key", post(integration_connect_key))
        .route(
            "/api/integration/{integrationID}/connect/oauth/{attemptID}",
            get(integration_oauth_status).delete(integration_oauth_cancel),
        )
        .route("/api/integration/{integrationID}/connect/oauth/{attemptID}/complete", post(integration_oauth_complete))
        .route("/api/credential", get(credential_list).post(credential_create))
        .route("/api/credential/{credentialID}", patch(credential_update).delete(credential_remove))
        .route("/api/credential/{credentialID}/activate", post(credential_activate))
        .route("/api/session", get(session_list).post(session_create))
        .route("/api/session/active", get(runtime::session_active))
        .route("/api/session/{sessionID}", get(session_get).patch(session_update).delete(session_remove))
        .route("/api/session/{sessionID}/message", get(runtime::session_messages))
        .route("/api/session/{sessionID}/message/{messageID}", get(runtime::session_message_get))
        .route("/api/session/{sessionID}/prompt", post(runtime::session_prompt))
        .route("/api/session/{sessionID}/interrupt", post(runtime::session_interrupt))
        .route("/api/session/{sessionID}/synthetic", post(runtime::session_synthetic))
        .route("/api/session/{sessionID}/agent", post(runtime::session_switch_agent))
        .route("/api/session/{sessionID}/model", post(runtime::session_switch_model))
        .route("/api/session/{sessionID}/context", get(runtime::session_context))
        .route("/api/session/{sessionID}/diff", get(runtime::session_diff))
        .route("/api/session/{sessionID}/inbox", get(runtime::session_inbox_list))
        .route("/api/session/{sessionID}/view", post(runtime::session_view))
        .route("/api/session/{sessionID}/background", post(runtime::session_background))
        .route("/api/experimental/session/{sessionID}/wait", post(runtime::session_wait))
        .route("/api/agent", get(basic::agent_list))
        .route("/api/agent/{agentID}", get(basic::agent_get))
        .route("/api/config", get(basic::config_get))
        .route("/api/config/shell", get(basic::config_shells))
        .route("/api/experimental/config", patch(basic::config_update))
        .route("/api/fs/read/{*rel}", get(basic::fs_read))
        .route("/api/fs/list", get(basic::fs_list))
        .route("/api/fs/find", get(basic::fs_find))
        .route("/api/experimental/fs/write", post(basic::fs_write))
        .route("/api/experimental/fs/watch", post(basic::fs_watch).delete(basic::fs_watch))
        .route("/api/vcs", get(basic::vcs_get))
        .route("/api/vcs/base", get(basic::vcs_base))
        .route("/api/vcs/status", get(basic::vcs_status))
        .route("/api/vcs/branch", get(basic::vcs_branch_list))
        .route("/api/vcs/diff", get(basic::vcs_diff))
        .route("/api/vcs/init", post(basic::vcs_init))
        .route("/api/permission/request", get(basic::permission_request_list))
        .route("/api/permission/saved", get(basic::permission_saved_list))
        .route("/api/permission/saved/{id}", patch(basic::permission_saved_update).delete(basic::permission_saved_remove))
        .route(
            "/api/session/{sessionID}/permission",
            get(basic::session_permission_list).post(basic::session_permission_create),
        )
        .route(
            "/api/session/{sessionID}/permission/{requestID}",
            get(basic::session_permission_get),
        )
        .route("/api/session/{sessionID}/permission/{requestID}/reply", post(basic::session_permission_reply))
        .route("/api/mcp", get(basic::mcp_list))
        .route("/api/mcp/resource", get(basic::mcp_resource))
        .route("/api/experimental/mcp/{server}", post(basic::mcp_mutation).put(basic::mcp_mutation).delete(basic::mcp_mutation))
        .route("/api/experimental/mcp/{server}/connect", post(basic::mcp_mutation))
        .route("/api/experimental/mcp/{server}/disconnect", post(basic::mcp_mutation))
        .route("/api/pty", get(basic::pty_list).post(basic::pty_create))
        .route(
            "/api/pty/{ptyID}",
            get(basic::pty_get).put(basic::pty_update).delete(basic::pty_remove),
        )
        .route("/api/pty/{ptyID}/connect-token", post(basic::pty_token))
        .route("/api/shell", get(basic::shell_list).post(basic::shell_create))
        .route("/api/command", get(basic::command_list))
        .route("/api/event", get(event_stream))
        // Legacy aliases kept for older clients.
        .route("/global/event", get(event_stream))
        .route("/event", get(event_stream))
        .layer(middleware::from_fn_with_state(state.clone(), basic_auth))
        .with_state(state)
}

// ---------- handlers ----------

pub fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "message": message }))).into_response()
}

async fn basic_auth(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let Some(password) = &state.password else {
        return next.run(request).await;
    };
    let header = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if let Some(encoded) = header.strip_prefix("Basic ") {
        if let Ok(decoded) = B64.decode(encoded.trim()) {
            if let Ok(text) = String::from_utf8(decoded) {
                if let Some((user, pw)) = text.split_once(':') {
                    if user == "opencode" && pw == password {
                        return next.run(request).await;
                    }
                }
            }
        }
    }
    error(StatusCode::UNAUTHORIZED, "Unauthorized")
}

async fn info(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({
        "version": VERSION,
        "pid": std::process::id(),
        "hostname": hostname(),
        "urls": [state.url.clone()],
        "paths": { "tmp": state.tmp.clone() },
        "capabilities": { "persistentPty": false },
    }))
}

async fn location_get(State(state): State<Arc<AppState>>, Query(query): Query<HashMap<String, String>>) -> Response {
    let directory = state.location_ref(&query);
    let db = state.db.lock().await;
    match db.ensure_project(&directory) {
        Ok((id, project_dir)) => Json(json!({
            "directory": directory,
            "project": { "id": id, "directory": project_dir, "canonical": project_dir },
        }))
        .into_response(),
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn location_reload() -> StatusCode {
    StatusCode::NO_CONTENT
}

async fn project_list(State(state): State<Arc<AppState>>, Query(query): Query<HashMap<String, String>>) -> Response {
    let include_archived = query.get("archived").map(|v| v == "true").unwrap_or(false);
    let db = state.db.lock().await;
    match db.projects(include_archived) {
        Ok(projects) => Json(json!(projects)).into_response(),
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn provider_list(State(state): State<Arc<AppState>>, Query(query): Query<HashMap<String, String>>) -> Response {
    let credentials = state.credentials().await;
    state.envelope(&query, json!(catalog::providers(&credentials))).into_response()
}

async fn provider_get(
    State(state): State<Arc<AppState>>,
    AxPath(provider_id): AxPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let credentials = state.credentials().await;
    match catalog::provider_by_id(&provider_id, &credentials) {
        Some(provider) => state.envelope(&query, provider).into_response(),
        None => error(StatusCode::NOT_FOUND, &format!("Provider not found: {provider_id}")),
    }
}

async fn model_list(State(state): State<Arc<AppState>>, Query(query): Query<HashMap<String, String>>) -> Response {
    let credentials = state.credentials().await;
    let mut models = catalog::models(&credentials);
    if let Some(types) = query.get("types") {
        let wanted: Vec<&str> = types.split(',').collect();
        if !wanted.iter().any(|t| *t == "chat") {
            models.retain(|m| wanted.contains(&m["type"].as_str().unwrap_or("chat")));
        }
    }
    state.envelope(&query, json!(models)).into_response()
}

async fn model_default(State(state): State<Arc<AppState>>, Query(query): Query<HashMap<String, String>>) -> Response {
    let credentials = state.credentials().await;
    match catalog::default_model(&credentials) {
        Some(model) => state.envelope(&query, model).into_response(),
        None => Json(json!({ "location": { "directory": state.location_ref(&query) } })).into_response(),
    }
}

async fn integration_list(State(state): State<Arc<AppState>>, Query(query): Query<HashMap<String, String>>) -> Response {
    let credentials = state.credentials().await;
    state.envelope(&query, json!(catalog::integrations(&credentials))).into_response()
}

async fn integration_get(
    State(state): State<Arc<AppState>>,
    AxPath(integration_id): AxPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let credentials = state.credentials().await;
    match catalog::integrations(&credentials).into_iter().find(|i| i["id"] == json!(integration_id)) {
        Some(integration) => state.envelope(&query, integration).into_response(),
        None => error(StatusCode::NOT_FOUND, &format!("Integration not found: {integration_id}")),
    }
}

async fn integration_oauth_connect(
    State(state): State<Arc<AppState>>,
    AxPath(integration_id): AxPath<String>,
    Query(query): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    let method_id = payload.get("methodID").and_then(Value::as_str).unwrap_or("");
    let label = payload.get("label").and_then(Value::as_str).map(str::to_string);
    match state.oauth.begin(&integration_id, method_id, label).await {
        Ok(attempt) => state.envelope(&query, attempt).into_response(),
        Err(err) => error(StatusCode::BAD_REQUEST, &err.to_string()),
    }
}

async fn integration_oauth_status(
    State(state): State<Arc<AppState>>,
    AxPath((integration_id, attempt_id)): AxPath<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let _ = integration_id;
    match state.oauth.status(&attempt_id).await {
        Ok(Some(status)) => state.envelope(&query, status).into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, &format!("Attempt not found: {attempt_id}")),
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn integration_oauth_complete(
    State(state): State<Arc<AppState>>,
    AxPath((_integration_id, attempt_id)): AxPath<(String, String)>,
    Json(payload): Json<Value>,
) -> Response {
    if let Some(code) = payload.get("code").and_then(Value::as_str) {
        if let Err(err) = state.oauth.submit(&attempt_id, code).await {
            return error(StatusCode::BAD_REQUEST, &err.to_string());
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn integration_oauth_cancel(
    State(state): State<Arc<AppState>>,
    AxPath((_integration_id, attempt_id)): AxPath<(String, String)>,
) -> Response {
    let _ = state.oauth.cancel(&attempt_id).await;
    StatusCode::NO_CONTENT.into_response()
}

async fn integration_connect_key(
    State(state): State<Arc<AppState>>,
    AxPath(integration_id): AxPath<String>,
    Json(payload): Json<Value>,
) -> Response {
    let Some(key) = payload.get("key").and_then(Value::as_str) else {
        return error(StatusCode::BAD_REQUEST, "key is required");
    };
    let mut value = json!({ "type": "key", "key": key });
    if let Some(answer) = payload.get("answer") {
        if !answer.is_null() {
            value["metadata"] = answer.clone();
        }
    }
    let label = payload
        .get("label")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| integration_display_name(&integration_id));
    let entry = {
        let db = state.db.lock().await;
        match db.credential_create(&json!({ "integrationID": integration_id, "label": label, "value": value })) {
            Ok(entry) => entry,
            Err(err) => {
                let message = err.to_string();
                let status =
                    if message.starts_with("conflict") { StatusCode::CONFLICT } else { StatusCode::BAD_REQUEST };
                return error(status, &message);
            }
        }
    };
    state.emit("credential.updated", json!({ "integrationID": integration_id, "credentialID": entry["id"] }));
    for event_type in ["integration.updated", "provider.updated", "model.updated"] {
        state.emit(event_type, json!({}));
    }
    StatusCode::NO_CONTENT.into_response()
}

fn integration_display_name(integration_id: &str) -> String {
    rust_code_core::catalog::provider_name(integration_id).to_string()
}

async fn credential_list(State(state): State<Arc<AppState>>) -> Response {
    let credentials = state.credentials().await;
    Json(json!({ "data": credentials })).into_response()
}

async fn credential_create(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    let entry = {
        let db = state.db.lock().await;
        match db.credential_create(&payload) {
            Ok(entry) => entry,
            Err(err) => {
                let message = err.to_string();
                let status =
                    if message.starts_with("conflict") { StatusCode::CONFLICT } else { StatusCode::BAD_REQUEST };
                return error(status, &message);
            }
        }
    };
    state.emit(
        "credential.updated",
        json!({ "integrationID": entry["integrationID"], "credentialID": entry["id"] }),
    );
    Json(json!({ "data": entry })).into_response()
}

async fn credential_update(
    State(state): State<Arc<AppState>>,
    AxPath(credential_id): AxPath<String>,
    Json(payload): Json<Value>,
) -> Response {
    let Some(label) = payload.get("label").and_then(Value::as_str) else {
        return error(StatusCode::BAD_REQUEST, "label is required");
    };
    let db = state.db.lock().await;
    match db.credential_update_label(&credential_id, label) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => error(StatusCode::NOT_FOUND, &format!("Credential not found: {credential_id}")),
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn credential_activate(State(state): State<Arc<AppState>>, AxPath(credential_id): AxPath<String>) -> Response {
    let result = {
        let db = state.db.lock().await;
        db.credential_activate(&credential_id)
    };
    match result {
        Ok(true) => {
            let entry = {
                let db = state.db.lock().await;
                db.credential_get(&credential_id).ok().flatten()
            };
            if let Some(entry) = entry {
                state.emit(
                    "credential.switched",
                    json!({ "integrationID": entry["integrationID"], "credentialID": credential_id }),
                );
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => error(StatusCode::NOT_FOUND, &format!("Credential not found: {credential_id}")),
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn credential_remove(State(state): State<Arc<AppState>>, AxPath(credential_id): AxPath<String>) -> Response {
    let entry = {
        let db = state.db.lock().await;
        db.credential_get(&credential_id).ok().flatten()
    };
    let removed = {
        let db = state.db.lock().await;
        db.credential_remove(&credential_id)
    };
    match removed {
        Ok(true) => {
            if let Some(entry) = entry {
                state.emit(
                    "credential.updated",
                    json!({ "integrationID": entry["integrationID"], "credentialID": credential_id }),
                );
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => error(StatusCode::NOT_FOUND, &format!("Credential not found: {credential_id}")),
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn session_list(State(state): State<Arc<AppState>>, Query(query): Query<HashMap<String, String>>) -> Response {
    let filter = SessionFilter {
        order: query.get("order").cloned().unwrap_or_else(|| "desc".into()),
        search: query.get("search").cloned(),
        parent_id: query.get("parentID").cloned(),
        archived: query.get("archived").map(|v| v == "true"),
        directory: query.get("directory").cloned(),
        project: query.get("project").cloned(),
        limit: query.get("limit").and_then(|v| v.parse().ok()).unwrap_or(50),
    };
    let db = state.db.lock().await;
    match db.sessions(&filter) {
        Ok(sessions) => Json(json!({ "data": sessions, "cursor": {} })).into_response(),
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn session_create(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    let directory = payload
        .get("location")
        .and_then(|l| l.get("directory"))
        .and_then(Value::as_str)
        .unwrap_or(&state.directory)
        .to_string();
    let session = {
        let db = state.db.lock().await;
        match db.session_create(&payload, &directory) {
            Ok(session) => session,
            Err(err) => return error(StatusCode::BAD_REQUEST, &err.to_string()),
        }
    };
    state.emit("session.updated", json!({ "info": session }));
    Json(json!({ "data": session })).into_response()
}

async fn session_get(State(state): State<Arc<AppState>>, AxPath(session_id): AxPath<String>) -> Response {
    let db = state.db.lock().await;
    match db.session_get(&session_id) {
        Ok(Some(session)) => Json(json!({ "data": session })).into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, &format!("Session not found: {session_id}")),
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn session_update(
    State(state): State<Arc<AppState>>,
    AxPath(session_id): AxPath<String>,
    Json(payload): Json<Value>,
) -> Response {
    {
        let db = state.db.lock().await;
        if let Err(err) = db.session_update(&session_id, &payload) {
            return error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
        }
    }
    session_get(State(state), AxPath(session_id)).await
}

async fn session_remove(State(state): State<Arc<AppState>>, AxPath(session_id): AxPath<String>) -> Response {
    let db = state.db.lock().await;
    match db.session_remove(&session_id) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => error(StatusCode::NOT_FOUND, &format!("Session not found: {session_id}")),
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn event_stream(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    sse(state.events.subscribe())
}

fn sse(rx: broadcast::Receiver<Value>) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    use futures_util::StreamExt;
    let connected = Event::default().json_data(json!({
        "id": format!("evt_{}", rust_code_core::ids::ascending()),
        "created": rust_code_core::now_ms(),
        "type": "server.connected",
        "data": { "stream": URL_SAFE_NO_PAD.encode(rand::random::<u128>().to_le_bytes()) },
    }));
    let initial = futures_util::stream::iter(vec![Ok::<Event, Infallible>(
        connected.unwrap_or_else(|_| Event::default().data("{}")),
    )]);
    let stream = tokio_stream::wrappers::BroadcastStream::new(rx).filter_map(|item| async move {
        let value = item.ok()?;
        Some(Ok(Event::default().json_data(value).unwrap_or_else(|_| Event::default().data("{}"))))
    });
    Sse::new(initial.chain(stream)).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

pub fn hostname() -> Option<String> {
    std::env::var("COMPUTERNAME").ok().or_else(|| std::env::var("HOSTNAME").ok())
}

// ---------- service.json registration ----------

pub fn state_dir() -> std::path::PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            home.join(".local").join("state")
        })
        .join("opencode")
}

pub fn registration_is_alive(registration: &Value) -> bool {
    let Some(url) = registration.get("url").and_then(Value::as_str) else {
        return false;
    };
    let Some(host_port) = url
        .trim_end_matches('/')
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .map(|rest| rest.split('/').next().unwrap_or("").to_string())
    else {
        return false;
    };
    std::net::TcpStream::connect_timeout(
        &host_port.parse::<SocketAddr>().unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], 0))),
        Duration::from_millis(500),
    )
    .is_ok()
}

pub fn write_service_registration(url: &str, password: &str) -> anyhow::Result<std::path::PathBuf> {
    let dir = state_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("service.json");
    if path.exists() {
        if let Ok(existing) = serde_json::from_slice::<Value>(&std::fs::read(&path)?) {
            let ours = existing.get("pid").and_then(Value::as_u64) == Some(std::process::id() as u64);
            if !ours && registration_is_alive(&existing) {
                anyhow::bail!(
                    "Another OpenCode service is already registered at {} (pid {:?}). Stop it first.",
                    existing.get("url").and_then(Value::as_str).unwrap_or("?"),
                    existing.get("pid")
                );
            }
        }
    }
    let registration = json!({
        "id": URL_SAFE_NO_PAD.encode(rand::random::<u128>().to_le_bytes()),
        "version": VERSION,
        "url": url,
        "pid": std::process::id(),
        "password": password,
    });
    std::fs::write(&path, serde_json::to_vec_pretty(&registration)?)?;
    Ok(path)
}

/// Start the HTTP surface on an ephemeral loopback port inside the caller's tokio
/// runtime. Returns `(url, password)`; used by rust-desktop to embed the server
/// in-process instead of spawning any sidecar.
pub async fn serve_in_process(directory: String, tmp: String) -> anyhow::Result<(String, String)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let url = format!("http://127.0.0.1:{port}");
    let password = std::env::var("RUST_CODE_PASSWORD").unwrap_or_else(|_| random_password());
    let state = bootstrap(directory, tmp, url.clone(), Some(password.clone()))?;
    let app = build_router(state);
    tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            eprintln!("[rust-code] embedded server stopped: {err}");
        }
    });
    Ok((url, password))
}

pub fn random_password() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_shape_matches_location_response() {
        let (events, _) = broadcast::channel(8);
        let db = Arc::new(Mutex::new(Db::open_in_memory().unwrap()));
        let state = new_state(
            db.clone(),
            OauthManager::new(db, Arc::new(|_| {})),
            events,
            "C:/work".into(),
            "C:/tmp".into(),
            "http://127.0.0.1:1".into(),
            None,
        );
        let mut query = HashMap::new();
        let envelope = state.envelope(&query, json!({ "ok": true }));
        assert_eq!(envelope.0["location"], json!({ "directory": "C:/work" }));
        assert_eq!(envelope.0["data"], json!({ "ok": true }));

        query.insert("location[directory]".to_string(), "D:/other".to_string());
        let envelope = state.envelope(&query, json!([]));
        assert_eq!(envelope.0["location"], json!({ "directory": "D:/other" }));
    }

    #[test]
    fn router_registers_the_chat_surface() {
        let (events, _) = broadcast::channel(8);
        let db = Arc::new(Mutex::new(Db::open_in_memory().unwrap()));
        let state = new_state(
            db.clone(),
            OauthManager::new(db, Arc::new(|_| {})),
            events,
            "C:/work".into(),
            "C:/tmp".into(),
            "http://127.0.0.1:1".into(),
            None,
        );
        let _ = build_router(state);
    }
}
