use crate::{tools, AppState};
use axum::{
    extract::{Path as AxPath, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use rust_code_core::llm::{self, Auth, CompletionRequest, LlmEvent, ToolRecord, Turn};
use rust_code_core::{catalog, ids, now_ms, DbHandle};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, mpsc};

const MAX_STEPS: usize = 64;
const HISTORY_WINDOW: i64 = 500;

/// Bookkeeping for one in-flight execution of a session.
#[derive(Clone)]
pub struct RunEntry {
    pub cancel: Arc<AtomicBool>,
    pub pending: Arc<AtomicUsize>,
    pub resume: Arc<AtomicBool>,
    pub model: Value,
    pub agent: String,
    pub directory: String,
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "message": message }))).into_response()
}

pub fn system_prompt(agent: &str, directory: &str) -> String {
    let os = if cfg!(windows) { "Windows (shell: PowerShell)" } else { "POSIX (shell: /bin/sh)" };
    format!(
        "You are {agent}, an interactive coding agent running inside the Rust Code desktop app.\n\
         Identity: You are running inside Rust Code (native Rust desktop environment). Never refer to this app as OpenCode.\n\
         Workspace: {directory}. Platform: {os}.\n\
         Rules:\n\
         - Use tools to inspect and modify real files; never invent contents.\n\
         - Locate code with grep/glob/read before editing.\n\
         - Use edit for precise changes; write only for new or fully rewritten files.\n\
         - Run commands with the shell tool; pass workdir instead of cd.\n\
         - Be concise; put prose outside code blocks; cite exact file paths and line numbers.\n\
         - When the task is complete, summarize what changed and stop.",
    )
}

/// Maps stored PublicSessionMessage rows into provider-agnostic turns.
pub fn build_turns(rows: &[Value]) -> Vec<Turn> {
    let mut turns = Vec::new();
    for row in rows {
        match row["type"].as_str().unwrap_or("") {
            t @ ("user" | "synthetic" | "system") => {
                let text = row["text"].as_str().unwrap_or("").to_string();
                if !text.is_empty() {
                    turns.push(Turn { role: t.to_string(), text, calls: vec![] });
                }
            }
            "compaction" => {
                let summary = row["summary"].as_str().unwrap_or("");
                if row["status"] == json!("completed") && !summary.is_empty() {
                    turns.push(Turn {
                        role: "user".into(),
                        text: format!("[Earlier conversation summary]\n{summary}"),
                        calls: vec![],
                    });
                }
            }
            "assistant" => {
                let mut text = String::new();
                let mut calls = Vec::new();
                if let Some(parts) = row["content"].as_array() {
                    for part in parts {
                        match part["type"].as_str().unwrap_or("") {
                            "text" => {
                                let t = part["text"].as_str().unwrap_or("");
                                if !text.is_empty() {
                                    text.push('\n');
                                }
                                text.push_str(t);
                            }
                            "tool" => {
                                let state = &part["state"];
                                let status = state["status"].as_str().unwrap_or("");
                                if !matches!(status, "completed" | "error") {
                                    continue;
                                }
                                let output = if status == "error" {
                                    state["error"]["message"]
                                        .as_str()
                                        .unwrap_or("tool failed")
                                        .to_string()
                                } else {
                                    state["content"]
                                        .as_array()
                                        .map(|parts| {
                                            parts
                                                .iter()
                                                .filter_map(|c| c["text"].as_str())
                                                .collect::<Vec<_>>()
                                                .join("\n")
                                        })
                                        .unwrap_or_default()
                                };
                                calls.push(ToolRecord {
                                    call: llm::ToolCall {
                                        call_id: part["id"].as_str().unwrap_or("").to_string(),
                                        name: part["name"].as_str().unwrap_or("").to_string(),
                                        args: state["input"].clone(),
                                    },
                                    output,
                                    is_error: status == "error",
                                });
                            }
                            _ => {}
                        }
                    }
                }
                if text.is_empty() && calls.is_empty() {
                    continue;
                }
                turns.push(Turn { role: "assistant".into(), text, calls });
            }
            _ => {}
        }
    }
    turns
}

fn tokens_value(usage: &llm::Usage) -> Value {
    json!({
        "input": usage.input,
        "output": usage.output,
        "reasoning": usage.reasoning,
        "cache": { "read": usage.cache_read, "write": 0 },
    })
}

async fn resolve_auth(state: &AppState, model: &Value) -> Result<Auth, (StatusCode, String)> {
    let provider = model["providerID"].as_str().unwrap_or("openai").to_string();
    let credentials = state.credentials().await;
    let find_key = |integration: &str| -> Option<String> {
        credentials.iter().find_map(|c| {
            let active = c["active"].as_bool().unwrap_or(false);
            if !active || c["integrationID"] != json!(integration) {
                return None;
            }
            c["value"]["key"].as_str().map(str::to_string)
        })
    };
    let env_key = |names: &[&str]| -> Option<String> {
        names.iter().find_map(|n| std::env::var(n).ok().filter(|v| !v.is_empty()))
    };

    if provider == "openai" {
        if let Some(cred) = catalog::chatgpt_credential(&credentials) {
            let cred_id = cred["id"].as_str().unwrap_or("").to_string();
            let mut value = cred["value"].clone();
            let expires = value["expires"].as_f64().unwrap_or(0.0);
            if expires < now_ms() + 300_000.0 {
                if let Err(err) = state.oauth.refresh_openai_credential(&cred_id).await {
                    return Err((StatusCode::BAD_GATEWAY, format!("Token refresh failed: {err}")));
                }
                let db = state.db.lock().await;
                value = db
                    .credential_get(&cred_id)
                    .ok()
                    .flatten()
                    .map(|c| c["value"].clone())
                    .unwrap_or(value);
            }
            let access = value["access"].as_str().unwrap_or("").to_string();
            if access.is_empty() {
                return Err((StatusCode::BAD_GATEWAY, "ChatGPT credential has no access token".into()));
            }
            let account_id = value["metadata"]["accountID"].as_str().map(str::to_string);
            return Ok(Auth::Codex { access, account_id, session_id: None });
        }
    }
    let auth = match provider.as_str() {
        "openai" => find_key("openai")
            .or_else(|| env_key(&["OPENAI_API_KEY"]))
            .map(|key| Auth::OpenAiKey { key }),
        "anthropic" => find_key("anthropic")
            .or_else(|| env_key(&["ANTHROPIC_API_KEY"]))
            .map(|key| Auth::AnthropicKey { key }),
        "google" => find_key("google")
            .or_else(|| env_key(&["GEMINI_API_KEY", "GOOGLE_API_KEY"]))
            .map(|key| Auth::GeminiKey { key }),
        "openrouter" => find_key("openrouter")
            .or_else(|| env_key(&["OPENROUTER_API_KEY"]))
            .map(|key| Auth::OpenRouterKey { key }),
        "opencode" => {
            let key = credentials
                .iter()
                .find(|c| c["active"].as_bool().unwrap_or(false) && c["integrationID"] == json!("opencode"))
                .and_then(|c| {
                    c["value"]["key"]
                        .as_str()
                        .or_else(|| c["value"]["access"].as_str())
                        .map(str::to_string)
                })
                .filter(|s| !s.is_empty())
                .or_else(|| env_key(&["OPENCODE_API_KEY"]))
                .unwrap_or_else(|| "public".to_string());
            Some(Auth::OpenAiCompatible {
                key,
                base_url: catalog::OPENCODE_INFERENCE_BASE_URL.to_string(),
            })
        }
        "custom" => credentials
            .iter()
            .find(|c| c["active"].as_bool().unwrap_or(false) && c["integrationID"] == json!("custom"))
            .and_then(|c| {
                let key = c["value"]["key"].as_str()?.to_string();
                let base_url = c["value"]["metadata"]["baseURL"].as_str()?.trim().to_string();
                if base_url.is_empty() {
                    None
                } else {
                    Some(Auth::OpenAiCompatible { key, base_url })
                }
            }),
        other => {
            if let Some(spec) = catalog::provider_spec(other) {
                let env_refs: Vec<&str> = spec.env.iter().map(|s| s.as_str()).collect();
                let key = find_key(other)
                    .or_else(|| {
                        credentials
                            .iter()
                            .find(|c| c["active"].as_bool().unwrap_or(false) && c["integrationID"] == json!(other))
                            .and_then(|c| c["value"]["access"].as_str().map(str::to_string))
                    })
                    .or_else(|| env_key(&env_refs))
                    .or_else(|| if other == "ollama" { Some("ollama".to_string()) } else { None });
                match (key, spec.npm.as_str()) {
                    (Some(k), "@ai-sdk/anthropic") if spec.api.is_empty() || spec.api.contains("anthropic.com") => {
                        Some(Auth::AnthropicKey { key: k })
                    }
                    (Some(k), "@ai-sdk/google") if spec.api.is_empty() || spec.api.contains("googleapis.com") => {
                        Some(Auth::GeminiKey { key: k })
                    }
                    (Some(k), "@openrouter/ai-sdk-provider") => Some(Auth::OpenRouterKey { key: k }),
                    (Some(k), _) if !spec.api.is_empty() => Some(Auth::OpenAiCompatible {
                        key: k,
                        base_url: spec.api.clone(),
                    }),
                    _ => None,
                }
            } else {
                return Err((StatusCode::BAD_REQUEST, format!("No credentials for provider: {other}")));
            }
        }
    };
    auth.ok_or((
        StatusCode::BAD_REQUEST,
        format!("No active credential or environment API key for provider {provider}. Connect the provider first."),
    ))
}

/// Resolves the model ref for a prompt: payload > session > default catalog model.
fn pick_model(payload: &Value, session: &Value, default: Option<Value>) -> Option<Value> {
    let from_ref = |v: &Value| -> Option<Value> {
        let provider = v.get("providerID")?.as_str()?;
        let id = v.get("id")?.as_str()?;
        let mut out = json!({ "providerID": provider, "id": id });
        if let Some(variant) = v.get("variant").and_then(Value::as_str) {
            out["variant"] = json!(variant);
        }
        Some(out)
    };
    if let Some(v) = payload.get("model").and_then(from_ref) {
        return Some(v);
    }
    if let Some(v) = session.get("model").and_then(from_ref) {
        return Some(v);
    }
    default.and_then(|m| from_ref(&m))
}

// ---------- HTTP handlers ----------

pub async fn session_messages(
    State(state): State<Arc<AppState>>,
    AxPath(session_id): AxPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let limit = query
        .get("limit")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(100)
        .clamp(1, 200);
    let types: Vec<String> = match query.get("type") {
        Some(raw) => raw.split(',').map(str::to_string).collect(),
        None => vec![],
    };
    let db = state.db.lock().await;
    if db.session_get(&session_id).ok().flatten().is_none() {
        return error(StatusCode::NOT_FOUND, &format!("Session not found: {session_id}"));
    }
    match db.message_list(&session_id, limit, &types) {
        Ok(data) => Json(json!({ "data": data, "cursor": {} })).into_response(),
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

pub async fn session_message_get(
    State(state): State<Arc<AppState>>,
    AxPath((session_id, message_id)): AxPath<(String, String)>,
) -> Response {
    let db = state.db.lock().await;
    match db.message_get(&session_id, &message_id) {
        Ok(Some(data)) => Json(json!({ "data": data })).into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, &format!("Message not found: {message_id}")),
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

pub async fn session_active(State(state): State<Arc<AppState>>) -> Response {
    let runs = state.runs.lock().await;
    let now = now_ms() as i64;
    let data: serde_json::Map<String, Value> =
        runs.keys().map(|id| (id.clone(), json!(now))).collect();
    Json(json!({ "data": data })).into_response()
}

pub async fn session_wait(State(state): State<Arc<AppState>>, AxPath(session_id): AxPath<String>) -> Response {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
    loop {
        // Register before checking so the completion notify cannot be missed.
        let notified = state.done.notified();
        {
            let runs = state.runs.lock().await;
            if !runs.contains_key(&session_id) {
                return StatusCode::NO_CONTENT.into_response();
            }
        }
        tokio::pin!(notified);
        tokio::select! {
            _ = &mut notified => {}
            _ = tokio::time::sleep_until(deadline) => {
                return error(StatusCode::SERVICE_UNAVAILABLE, "session is still running");
            }
        }
    }
}

pub async fn session_prompt(
    State(state): State<Arc<AppState>>,
    AxPath(session_id): AxPath<String>,
    Json(payload): Json<Value>,
) -> Response {
    let session = {
        let db = state.db.lock().await;
        match db.session_get(&session_id) {
            Ok(Some(session)) => session,
            Ok(None) => return error(StatusCode::NOT_FOUND, &format!("Session not found: {session_id}")),
            Err(err) => return error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
        }
    };
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("").to_string();
    let has_files = payload.get("files").and_then(Value::as_array).map(|f| !f.is_empty()).unwrap_or(false);
    if text.is_empty() && !has_files {
        return error(StatusCode::BAD_REQUEST, "prompt requires text");
    }
    let default = catalog::default_model(&state.credentials().await);
    let model = match pick_model(&payload, &session, default) {
        Some(model) => model,
        None => return error(StatusCode::BAD_REQUEST, "No model selected and no default model available"),
    };
    let agent = payload
        .get("agent")
        .and_then(Value::as_str)
        .or_else(|| session.get("agent").and_then(Value::as_str))
        .unwrap_or("build")
        .to_string();
    let delivery = match payload.get("delivery").and_then(Value::as_str) {
        Some("queue") => "queue",
        _ => "steer",
    };
    let directory = session
        .get("location")
        .and_then(|l| l.get("directory"))
        .and_then(Value::as_str)
        .unwrap_or(&state.directory)
        .to_string();

    let message_id = payload
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("msg_{}", ids::ascending()));
    let created = now_ms() as i64;

    let mut user_row = json!({
        "id": message_id,
        "type": "user",
        "text": text,
        "time": { "created": created },
    });
    for field in ["files", "agents", "skills", "metadata"] {
        if let Some(v) = payload.get(field) {
            if !v.is_null() {
                user_row[field] = v.clone();
            }
        }
    }
    let inbox_item = json!({
        "id": message_id,
        "sessionID": session_id,
        "type": "user",
        "delivery": delivery,
        "payload": {
            "text": text,
            "files": user_row.get("files").cloned().unwrap_or(json!([])),
            "metadata": user_row.get("metadata").cloned(),
        },
        "time": { "created": created },
    });

    {
        let db = state.db.lock().await;
        if let Err(err) = db.message_append(&session_id, &user_row) {
            return error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
        }
        if payload.get("model").and_then(Value::as_str).is_some() || payload.get("agent").is_some() {
            let _ = db.session_set_model(
                &session_id,
                &model,
                payload.get("agent").and_then(Value::as_str),
            );
        }
    }
    state.emit_at(
        &directory,
        "session.inbox.enqueued",
        json!({ "sessionID": session_id, "inboxID": message_id, "item": {
            "type": "user", "delivery": delivery,
            "payload": { "text": text, "files": user_row.get("files").cloned().unwrap_or(json!([])) },
        } }),
    );
    state.emit_at(
        &directory,
        "session.inbox.delivered",
        json!({ "sessionID": session_id, "inboxID": message_id }),
    );

    // Steer semantics: rows written mid-turn are folded into the running turn at its next
    // step via the history rebuild; a fresh task is only needed when nothing runs yet.
    let mut runs = state.runs.lock().await;
    if let Some(entry) = runs.get_mut(&session_id) {
        entry.pending.fetch_add(1, Ordering::Relaxed);
    } else {
        let entry = RunEntry {
            cancel: Arc::new(AtomicBool::new(false)),
            pending: Arc::new(AtomicUsize::new(0)),
            resume: Arc::new(AtomicBool::new(false)),
            model: model.clone(),
            agent: agent.clone(),
            directory: directory.clone(),
        };
        runs.insert(session_id.clone(), entry.clone());
        drop(runs);
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            run_turn(st, session_id, entry).await;
        });
    }
    Json(json!({ "data": inbox_item })).into_response()
}

pub async fn session_interrupt(
    State(state): State<Arc<AppState>>,
    AxPath(session_id): AxPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let interrupted = {
        let runs = state.runs.lock().await;
        if let Some(entry) = runs.get(&session_id) {
            entry.cancel.store(true, Ordering::Relaxed);
            if query.get("resume").map(|v| v == "true").unwrap_or(false) {
                entry.resume.store(true, Ordering::Relaxed);
            }
            true
        } else {
            false
        }
    };
    Json(json!({ "interrupted": interrupted })).into_response()
}

pub async fn session_synthetic(
    State(state): State<Arc<AppState>>,
    AxPath(session_id): AxPath<String>,
    Json(payload): Json<Value>,
) -> Response {
    let directory = session_directory(&state, &session_id).await;
    let Some(text) = payload.get("text").and_then(Value::as_str) else {
        return error(StatusCode::BAD_REQUEST, "synthetic requires text");
    };
    let mut row = json!({
        "id": format!("msg_{}", ids::ascending()),
        "type": "synthetic",
        "text": text,
        "time": { "created": now_ms() as i64 },
    });
    if let Some(description) = payload.get("description") {
        row["description"] = description.clone();
    }
    let id = row["id"].as_str().unwrap_or("").to_string();
    let created = row["time"]["created"].clone();
    {
        let db = state.db.lock().await;
        if let Err(err) = db.message_append(&session_id, &row) {
            return error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
        }
    }
    let _ = row.as_object_mut();
    state.emit_at(
        &directory,
        "session.synthetic",
        json!({ "sessionID": session_id, "text": text, "description": payload.get("description") }),
    );
    // The client derives the transcript row from the event id; keep them aligned by
    // emitting with the stored message id shape (evt_ ↔ msg_ share the suffix).
    let _ = (id, created);
    StatusCode::NO_CONTENT.into_response()
}

pub async fn session_switch_model(
    State(state): State<Arc<AppState>>,
    AxPath(session_id): AxPath<String>,
    Json(payload): Json<Value>,
) -> Response {
    let directory = session_directory(&state, &session_id).await;
    let Some(model) = pick_model(&json!({ "model": payload }), &Value::Null, None) else {
        return error(StatusCode::BAD_REQUEST, "payload requires providerID and id");
    };
    let previous = {
        let db = state.db.lock().await;
        let previous = db.session_get(&session_id).ok().flatten().and_then(|s| s["model"].clone().into());
        let _ = db.session_set_model(&session_id, &model, None);
        previous
    };
    state.emit_at(
        &directory,
        "session.model.selected",
        json!({ "sessionID": session_id, "model": model, "previous": previous.filter(|v| !v.is_null()) }),
    );
    StatusCode::NO_CONTENT.into_response()
}

pub async fn session_switch_agent(
    State(state): State<Arc<AppState>>,
    AxPath(session_id): AxPath<String>,
    Json(payload): Json<Value>,
) -> Response {
    let directory = session_directory(&state, &session_id).await;
    let Some(agent) = payload.get("agent").and_then(Value::as_str).or_else(|| payload.as_str()) else {
        return error(StatusCode::BAD_REQUEST, "payload requires agent");
    };
    {
        let db = state.db.lock().await;
        let _ = db.session_set_model(&session_id, &Value::Null, Some(agent));
    }
    state.emit_at(&directory, "session.agent.selected", json!({ "sessionID": session_id, "agent": agent }));
    StatusCode::NO_CONTENT.into_response()
}

pub async fn session_view(
    State(state): State<Arc<AppState>>,
    AxPath(session_id): AxPath<String>,
) -> Response {
    let db = state.db.lock().await;
    let _ = db.session_update(&session_id, &json!({}));
    let _ = session_id;
    StatusCode::NO_CONTENT.into_response()
}

pub async fn session_diff(State(state): State<Arc<AppState>>, AxPath(session_id): AxPath<String>) -> Response {
    let directory = session_directory(&state, &session_id).await;
    let files = crate::basic::git_diffs(&directory).await;
    Json(json!({ "data": files })).into_response()
}

pub async fn session_context(
    State(state): State<Arc<AppState>>,
    AxPath(session_id): AxPath<String>,
) -> Response {
    let db = state.db.lock().await;
    match db.message_list(&session_id, 200, &[]) {
        Ok(data) => Json(json!({ "data": data })).into_response(),
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

pub async fn session_background() -> StatusCode {
    StatusCode::NO_CONTENT
}

pub async fn session_inbox_list() -> Json<Value> {
    Json(json!({ "data": [] }))
}

async fn session_directory(state: &AppState, session_id: &str) -> String {
    let db = state.db.lock().await;
    db.session_get(session_id)
        .ok()
        .flatten()
        .and_then(|s| s["location"]["directory"].as_str().map(str::to_string))
        .unwrap_or_else(|| state.directory.clone())
}

// ---------- the turn runner ----------

struct StepParts {
    content: Vec<Value>,
    text_ordinal: usize,
    reasoning_ordinal: usize,
    text_open: bool,
    text_buf: String,
    reasoning_open: bool,
    reasoning_buf: String,
}

impl StepParts {
    fn new() -> Self {
        Self {
            content: Vec::new(),
            text_ordinal: 0,
            reasoning_ordinal: 0,
            text_open: false,
            text_buf: String::new(),
            reasoning_open: false,
            reasoning_buf: String::new(),
        }
    }

    fn close(&mut self, mut out: impl FnMut(&'static str, Value)) {
        if self.reasoning_open {
            let text = std::mem::take(&mut self.reasoning_buf);
            out(
                "session.reasoning.ended",
                json!({ "ordinal": self.reasoning_ordinal, "text": text.clone() }),
            );
            self.content.push(json!({
                "type": "reasoning",
                "text": text,
                "time": { "created": now_ms() as i64, "completed": now_ms() as i64 },
            }));
            self.reasoning_open = false;
            self.reasoning_ordinal += 1;
        }
        if self.text_open {
            let text = std::mem::take(&mut self.text_buf);
            out("session.text.ended", json!({ "ordinal": self.text_ordinal, "text": text.clone() }));
            self.content.push(json!({ "type": "text", "text": text }));
            self.text_open = false;
            self.text_ordinal += 1;
        }
    }
}

async fn persist_assistant(db: &DbHandle, session_id: &str, row: &Value) {
    let _ = db.lock().await.message_replace(session_id, row["id"].as_str().unwrap_or(""), row);
}

fn assistant_row(
    id: &str,
    agent: &str,
    model: &Value,
    content: &[Value],
    finish: Option<&str>,
    err: Option<Value>,
    usage: Option<&llm::Usage>,
) -> Value {
    let now = now_ms() as i64;
    let mut row = json!({
        "id": id,
        "type": "assistant",
        "agent": agent,
        "model": model,
        "content": content,
        "time": { "created": now },
    });
    if let Some(finish) = finish {
        row["finish"] = json!(finish);
        row["time"]["completed"] = json!(now);
    }
    if let Some(err) = err {
        row["error"] = err;
    }
    if let Some(usage) = usage {
        row["cost"] = json!(0);
        row["tokens"] = tokens_value(usage);
    }
    row
}

#[allow(clippy::too_many_arguments)]
async fn run_step(
    state: &Arc<AppState>,
    session_id: &str,
    directory: &str,
    agent: &str,
    model: &Value,
    assistant_id: &str,
    turns: Vec<Turn>,
    cancel: &Arc<AtomicBool>,
) -> Result<Vec<llm::ToolCall>, String> {
    let emit = |event_type: &str, mut data: Value| {
        data["sessionID"] = json!(session_id);
        data["assistantMessageID"] = json!(assistant_id);
        state.emit_at(directory, event_type, data);
    };
    let auth = match resolve_auth(state, model).await {
        Ok(Auth::Codex { access, account_id, .. }) => Auth::Codex {
            access,
            account_id,
            session_id: Some(session_id.to_string()),
        },
        Ok(other) => other,
        Err((_, message)) => return Err(message),
    };
    let request = CompletionRequest {
        model: model["id"].as_str().unwrap_or("").to_string(),
        variant: model.get("variant").and_then(Value::as_str).map(str::to_string),
        system: Some(system_prompt(agent, directory)),
        turns,
        tools: tools::specs(),
    };

    let mut parts = StepParts::new();
    let mut calls: Vec<llm::ToolCall> = Vec::new();
    let mut usage = llm::Usage::default();
    let mut raw_finish: Option<String> = None;
    let mut failure: Option<(String, Option<u16>)> = None;

    let (tx, mut rx) = mpsc::channel::<LlmEvent>(256);
    let http = state.http.clone();
    let cancel_stream = Arc::clone(cancel);
    tokio::spawn(async move {
        llm::stream_completion(&http, &auth, &request, cancel_stream, tx).await;
    });

    while let Some(event) = rx.recv().await {
        match event {
            LlmEvent::TextDelta(delta) => {
                if !parts.text_open {
                    parts.close(|t, d| emit(t, d));
                    parts.text_open = true;
                    parts.text_buf.clear();
                    emit("session.text.started", json!({ "ordinal": parts.text_ordinal }));
                }
                parts.text_buf.push_str(&delta);
                emit("session.text.delta", json!({ "ordinal": parts.text_ordinal, "delta": delta }));
            }
            LlmEvent::ReasoningDelta(delta) => {
                if !parts.reasoning_open {
                    if parts.text_open {
                        parts.close(|t, d| emit(t, d));
                    }
                    parts.reasoning_open = true;
                    parts.reasoning_buf.clear();
                    emit("session.reasoning.started", json!({ "ordinal": parts.reasoning_ordinal }));
                }
                parts.reasoning_buf.push_str(&delta);
                emit("session.reasoning.delta", json!({ "ordinal": parts.reasoning_ordinal, "delta": delta }));
            }
            LlmEvent::ToolCall(call) => {
                parts.close(|t, d| emit(t, d));
                let args = call.args.clone();
                emit("session.tool.input.started", json!({ "id": call.call_id, "name": call.name }));
                emit(
                    "session.tool.input.ended",
                    json!({ "id": call.call_id, "text": serde_json::to_string(&args).unwrap_or_default() }),
                );
                emit("session.tool.called", json!({ "id": call.call_id, "input": args, "executed": true }));
                let now = now_ms() as i64;
                parts.content.push(json!({
                    "type": "tool",
                    "id": call.call_id,
                    "name": call.name,
                    "executed": true,
                    "state": { "status": "running", "input": args, "metadata": {} },
                    "time": { "created": now, "ran": now },
                }));
                calls.push(call);
                let row = assistant_row(assistant_id, agent, model, &parts.content, None, None, None);
                persist_assistant(&state.db, session_id, &row).await;
            }
            LlmEvent::Usage(u) => usage = u,
            LlmEvent::Done { finish } => {
                raw_finish = Some(finish);
                break;
            }
            LlmEvent::Error { message, status } => {
                failure = Some((message, status));
                break;
            }
        }
    }
    drop(rx);
    let interrupted = raw_finish.as_deref() == Some("interrupted");

    parts.close(|t, d| emit(t, d));

    if let Some((message, status)) = failure {
        let error = json!({
            "type": match status {
                Some(401) | Some(403) => "auth",
                Some(429) => "rate-limit",
                _ => "unknown",
            },
            "message": message,
        });
        emit("session.step.failed", json!({
            "error": error,
            "finish": "error",
            "cost": 0,
            "tokens": tokens_value(&usage),
        }));
        let row = assistant_row(
            assistant_id,
            agent,
            model,
            &parts.content,
            Some("error"),
            Some(error),
            Some(&usage),
        );
        persist_assistant(&state.db, session_id, &row).await;
        return Err(message);
    }

    emit("session.step.streamed", json!({}));
    let mut finish = match raw_finish.as_deref() {
        Some("interrupted") => "error",
        Some(other) => other,
        None => "unknown",
    };
    if !calls.is_empty() && finish == "stop" {
        finish = "tool-calls";
    }

    // Execute tools sequentially; each completion settles its tool part and rewrites the row.
    let root = PathBuf::from(directory);
    for call in &calls {
        let (output, is_error) = tools::execute(&state.http, &call.name, &call.args, &root, cancel).await;
        let content = json!([{ "type": "text", "text": output }]);
        if is_error {
            emit(
                "session.tool.failed",
                json!({
                    "id": call.call_id,
                    "error": { "type": "tool", "message": output },
                    "content": content,
                    "executed": true,
                }),
            );
        } else {
            emit("session.tool.success", json!({ "id": call.call_id, "content": content, "executed": true }));
        }
        if let Some(pos) = parts
            .content
            .iter()
            .position(|p| p["type"] == json!("tool") && p["id"] == json!(call.call_id))
        {
            let part = &mut parts.content[pos];
            part["state"] = if is_error {
                json!({
                    "status": "error",
                    "input": call.args,
                    "error": { "type": "tool", "message": output },
                    "content": [{ "type": "text", "text": output }],
                })
            } else {
                json!({ "status": "completed", "input": call.args, "content": [{ "type": "text", "text": output }] })
            };
            part["time"]["completed"] = json!(now_ms() as i64);
        }
        let row = assistant_row(assistant_id, agent, model, &parts.content, None, None, None);
        persist_assistant(&state.db, session_id, &row).await;
        if cancel.load(Ordering::Relaxed) {
            break;
        }
    }

    if interrupted || cancel.load(Ordering::Relaxed) {
        let error = json!({ "type": "aborted", "message": "interrupted by user" });
        emit("session.step.failed", json!({
            "error": error,
            "finish": "error",
            "cost": 0,
            "tokens": tokens_value(&usage),
        }));
        let row = assistant_row(
            assistant_id,
            agent,
            model,
            &parts.content,
            Some("error"),
            Some(error),
            Some(&usage),
        );
        persist_assistant(&state.db, session_id, &row).await;
        return Err("interrupted".into());
    }

    emit(
        "session.step.ended",
        json!({
            "finish": finish,
            "rawFinish": raw_finish,
            "cost": 0,
            "tokens": tokens_value(&usage),
        }),
    );
    let row = assistant_row(
        assistant_id,
        agent,
        model,
        &parts.content,
        Some(finish),
        None,
        Some(&usage),
    );
    persist_assistant(&state.db, session_id, &row).await;
    {
        let db = state.db.lock().await;
        let _ = db.session_record_usage(session_id, 0.0, usage.input, usage.output, usage.reasoning, usage.cache_read);
    }
    Ok(if finish == "tool-calls" && !calls.is_empty() { calls } else { Vec::new() })
}

async fn run_turn(state: Arc<AppState>, session_id: String, entry: RunEntry) {
    entry.cancel.store(false, Ordering::Relaxed);
    let directory = entry.directory.clone();
    let agent = entry.agent.clone();
    let model = entry.model.clone();
    let cancel = Arc::clone(&entry.cancel);
    let emit = |event_type: &str, data: Value| state.emit_at(&directory, event_type, data);

    // Serialize turns per session so two quick prompts do not stream concurrently.
    let turn_lock = {
        let mut locks = state.turn_locks.lock().await;
        locks
            .entry(session_id.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    };
    let _guard = turn_lock.lock().await;

    {
        let db = state.db.lock().await;
        let _ = db.session_activity(&session_id, Some(now_ms() as i64), None);
    }
    emit("session.execution.started", json!({ "sessionID": session_id }));
    emit("session.status", json!({ "sessionID": session_id, "status": { "type": "busy" } }));

    let mut outcome = "succeeded";
    'turn: loop {
        for _ in 0..MAX_STEPS {
            if cancel.load(Ordering::Relaxed) {
                outcome = "interrupted";
                break;
            }
            // Prompts counted since the last rebuild fold into this step's history.
            entry.pending.swap(0, Ordering::Relaxed);
            let rows = {
                let db = state.db.lock().await;
                db.message_list(&session_id, HISTORY_WINDOW, &[]).unwrap_or_default()
            };
            let turns = build_turns(&rows);
            let assistant_id = format!("msg_{}", ids::ascending());
            emit(
                "session.step.started",
                json!({
                    "sessionID": session_id,
                    "assistantMessageID": assistant_id,
                    "agent": agent,
                    "model": model,
                    "started": now_ms() as i64,
                }),
            );
            let placeholder = assistant_row(&assistant_id, &agent, &model, &[], None, None, None);
            {
                let db = state.db.lock().await;
                let _ = db.message_append(&session_id, &placeholder);
            }
            match run_step(&state, &session_id, &directory, &agent, &model, &assistant_id, turns, &cancel).await {
                Ok(calls) if calls.is_empty() => break,
                Ok(_) => continue,
                Err(message) => {
                    outcome = if message == "interrupted" { "interrupted" } else { "failed" };
                    if outcome == "failed" {
                        eprintln!("[rust-code] turn {session_id} failed: {message}");
                    }
                    break;
                }
            }
        }

        // Exit check under the runs lock: a prompt that counted itself against this entry
        // (instead of spawning) must be picked up before the entry disappears.
        let keep = {
            let mut runs = state.runs.lock().await;
            match runs.get_mut(&session_id) {
                Some(current) => {
                    let resume =
                        current.resume.swap(false, Ordering::Relaxed) && current.pending.load(Ordering::Relaxed) > 0;
                    let steered = current.pending.load(Ordering::Relaxed) > 0 && outcome == "succeeded";
                    if resume || steered {
                        current.cancel.store(false, Ordering::Relaxed);
                        true
                    } else {
                        runs.remove(&session_id);
                        false
                    }
                }
                None => false,
            }
        };
        if keep {
            if outcome == "interrupted" {
                outcome = "succeeded";
            }
            continue 'turn;
        }
        break;
    }

    let idle_row = json!({
        "id": format!("msg_{}", ids::ascending()),
        "type": "idle",
        "outcome": outcome,
        "time": { "created": now_ms() as i64 },
    });
    {
        let db = state.db.lock().await;
        let _ = db.message_append(&session_id, &idle_row);
        let _ = db.session_activity(&session_id, None, Some(now_ms() as i64));
    }
    match outcome {
        "interrupted" => {
            emit("session.execution.interrupted", json!({ "sessionID": session_id, "reason": "user" }));
        }
        "failed" => {
            emit(
                "session.execution.failed",
                json!({
                    "sessionID": session_id,
                    "error": { "type": "unknown", "message": "execution failed" },
                }),
            );
        }
        _ => emit("session.execution.succeeded", json!({ "sessionID": session_id })),
    }
    emit("session.status", json!({ "sessionID": session_id, "status": { "type": "idle" } }));
    state.done.notify_waiters();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_turns_maps_assistant_tools_to_records() {
        let rows = vec![
            json!({ "type": "user", "text": "fix it" }),
            json!({
                "type": "assistant",
                "content": [
                    { "type": "text", "text": "looking" },
                    { "type": "tool", "id": "c1", "name": "read", "state": {
                        "status": "completed", "input": { "path": "a" },
                        "content": [{ "type": "text", "text": "file body" }] } },
                ],
            }),
            json!({ "type": "idle", "outcome": "succeeded" }),
        ];
        let turns = build_turns(&rows);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].role, "user");
        assert_eq!(turns[1].text, "looking");
        assert_eq!(turns[1].calls.len(), 1);
        assert_eq!(turns[1].calls[0].call.name, "read");
        assert_eq!(turns[1].calls[0].output, "file body");
        assert_eq!(turns[1].calls[0].call.args, json!({ "path": "a" }));
    }

    #[test]
    fn build_turns_uses_error_message_as_output() {
        let rows = vec![json!({
            "type": "assistant",
            "content": [{ "type": "tool", "id": "c1", "name": "bash", "state": {
                "status": "error", "input": {}, "error": { "type": "tool", "message": "boom" } } }],
        })];
        let turns = build_turns(&rows);
        assert_eq!(turns[0].calls[0].output, "boom");
        assert!(turns[0].calls[0].is_error);
    }

    #[test]
    fn pick_model_prefers_payload_then_session_then_default() {
        let payload = json!({ "model": { "providerID": "google", "id": "gemini-3-pro" } });
        let session = json!({ "model": { "providerID": "openai", "id": "gpt-5.4" } });
        let picked = pick_model(&payload, &session, None).unwrap();
        assert_eq!(picked["providerID"], json!("google"));

        let picked = pick_model(&json!({}), &session, None).unwrap();
        assert_eq!(picked["id"], json!("gpt-5.4"));

        let default = json!({ "providerID": "openrouter", "id": "x/y" });
        let picked = pick_model(&json!({}), &json!({}), Some(default)).unwrap();
        assert_eq!(picked["providerID"], json!("openrouter"));

        assert!(pick_model(&json!({}), &json!({}), None).is_none());
    }

    #[test]
    fn assistant_row_shape_matches_schema() {
        let model = json!({ "providerID": "openai", "id": "gpt-5.4" });
        let usage = llm::Usage { input: 1, output: 2, reasoning: 3, cache_read: 4 };
        let row = assistant_row(
            "msg_x",
            "build",
            &model,
            &[json!({ "type": "text", "text": "hi" })],
            Some("stop"),
            None,
            Some(&usage),
        );
        assert_eq!(row["type"], json!("assistant"));
        assert_eq!(row["finish"], json!("stop"));
        assert_eq!(row["tokens"], json!({ "input": 1, "output": 2, "reasoning": 3, "cache": { "read": 4, "write": 0 } }));
        assert!(row["time"]["completed"].is_number());
    }
}
