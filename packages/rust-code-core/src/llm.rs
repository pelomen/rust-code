use crate::openai::CODEX_BASE_URL;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub input: i64,
    pub output: i64,
    pub reasoning: i64,
    pub cache_read: i64,
}

#[derive(Debug, Clone)]
pub struct ToolCall {
    pub call_id: String,
    pub name: String,
    pub args: Value,
}

#[derive(Debug, Clone)]
pub struct ToolRecord {
    pub call: ToolCall,
    pub output: String,
    pub is_error: bool,
}

#[derive(Debug, Clone)]
pub struct Turn {
    pub role: String,
    pub text: String,
    pub calls: Vec<ToolRecord>,
}

pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub parameters: Value,
}

pub struct CompletionRequest {
    pub model: String,
    pub variant: Option<String>,
    pub system: Option<String>,
    pub turns: Vec<Turn>,
    pub tools: Vec<ToolSpec>,
}

pub enum LlmEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCall(ToolCall),
    Usage(Usage),
    Done { finish: String },
    Error { message: String, status: Option<u16> },
}

pub enum Auth {
    Codex {
        access: String,
        account_id: Option<String>,
        session_id: Option<String>,
    },
    OpenAiKey {
        key: String,
    },
    AnthropicKey {
        key: String,
    },
    GeminiKey {
        key: String,
    },
    OpenRouterKey {
        key: String,
    },
    OpenAiCompatible {
        key: String,
        base_url: String,
    },
}

enum Mode {
    Codex,
    OpenAiChat { base: String },
    Anthropic,
    Gemini,
}

impl Mode {
    fn from(auth: &Auth) -> Mode {
        match auth {
            Auth::Codex { .. } => Mode::Codex,
            Auth::OpenAiKey { .. } => Mode::OpenAiChat {
                base: "https://api.openai.com/v1".into(),
            },
            Auth::OpenRouterKey { .. } => Mode::OpenAiChat {
                base: "https://openrouter.ai/api/v1".into(),
            },
            Auth::OpenAiCompatible { base_url, .. } => Mode::OpenAiChat {
                base: base_url.trim_end_matches('/').to_string(),
            },
            Auth::AnthropicKey { .. } => Mode::Anthropic,
            Auth::GeminiKey { .. } => Mode::Gemini,
        }
    }
}

fn args_to_string(args: &Value) -> String {
    serde_json::to_string(args).unwrap_or_else(|_| "{}".into())
}

// ---------- request builders per wire format ----------

fn codex_body(req: &CompletionRequest) -> Value {
    let mut input: Vec<Value> = Vec::new();
    for turn in &req.turns {
        match turn.role.as_str() {
            "user" => input.push(json!({ "role": "user", "content": [{ "type": "input_text", "text": turn.text }] })),
            "system" => input.push(json!({ "role": "user", "content": [{ "type": "input_text", "text": turn.text }] })),
            _ => {
                if !turn.text.is_empty() {
                    input.push(json!({
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": turn.text }]
                    }));
                }
                for record in &turn.calls {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": record.call.call_id,
                        "name": record.call.name,
                        "arguments": args_to_string(&record.call.args),
                    }));
                    input.push(json!({
                        "type": "function_call_output",
                        "call_id": record.call.call_id,
                        "output": record.output,
                    }));
                }
            }
        }
    }
    let tools: Vec<Value> = req
        .tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "name": t.name,
                "description": t.description,
                "parameters": t.parameters,
                "strict": false,
            })
        })
        .collect();
    let mut body = json!({
        "model": req.model,
        "instructions": req.system.clone().unwrap_or_default(),
        "input": input,
        "tools": tools,
        "tool_choice": if tools.is_empty() { json!("none") } else { json!("auto") },
        "store": false,
        "stream": true,
    });
    if let Some(variant) = &req.variant {
        body["reasoning"] = json!({ "effort": variant });
    }
    body
}

fn chat_body(req: &CompletionRequest) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    if let Some(system) = &req.system {
        messages.push(json!({ "role": "system", "content": system }));
    }
    for turn in &req.turns {
        match turn.role.as_str() {
            "user" | "system" => messages.push(json!({ "role": "user", "content": turn.text })),
            _ => {
                let mut msg = json!({
                    "role": "assistant",
                    "content": if turn.text.is_empty() { Value::Null } else { json!(turn.text) },
                });
                if !turn.calls.is_empty() {
                    msg["tool_calls"] = json!(turn.calls.iter().map(|r| json!({
                        "id": r.call.call_id,
                        "type": "function",
                        "function": { "name": r.call.name, "arguments": args_to_string(&r.call.args) },
                    })).collect::<Vec<_>>());
                }
                messages.push(msg);
                for record in &turn.calls {
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": record.call.call_id,
                        "content": record.output,
                    }));
                }
            }
        }
    }
    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if !req.tools.is_empty() {
        body["tools"] = json!(req.tools.iter().map(|t| json!({
            "type": "function",
            "function": { "name": t.name, "description": t.description, "parameters": t.parameters },
        })).collect::<Vec<_>>());
        body["tool_choice"] = json!("auto");
    }
    body
}

fn anthropic_body(req: &CompletionRequest) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    for turn in &req.turns {
        match turn.role.as_str() {
            "user" => messages.push(json!({ "role": "user", "content": [{ "type": "text", "text": turn.text }] })),
            "system" => messages.push(json!({ "role": "user", "content": [{ "type": "text", "text": turn.text }] })),
            _ => {
                let mut blocks: Vec<Value> = Vec::new();
                if !turn.text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": turn.text }));
                }
                for record in &turn.calls {
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": record.call.call_id,
                        "name": record.call.name,
                        "input": record.call.args,
                    }));
                }
                if !blocks.is_empty() {
                    messages.push(json!({ "role": "assistant", "content": blocks }));
                }
                let results: Vec<Value> = turn
                    .calls
                    .iter()
                    .map(|record| {
                        json!({
                            "type": "tool_result",
                            "tool_use_id": record.call.call_id,
                            "content": record.output,
                            "is_error": record.is_error,
                        })
                    })
                    .collect();
                if !results.is_empty() {
                    messages.push(json!({ "role": "user", "content": results }));
                }
            }
        }
    }
    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "max_tokens": 16000,
        "stream": true,
    });
    if let Some(system) = &req.system {
        body["system"] = json!(system);
    }
    if !req.tools.is_empty() {
        body["tools"] = json!(req.tools.iter().map(|t| json!({
            "name": t.name,
            "description": t.description,
            "input_schema": t.parameters,
        })).collect::<Vec<_>>());
    }
    body
}

fn gemini_body(req: &CompletionRequest) -> Value {
    let mut contents: Vec<Value> = Vec::new();
    for turn in &req.turns {
        match turn.role.as_str() {
            "user" | "system" => contents.push(json!({
                "role": "user",
                "parts": [{ "text": turn.text }]
            })),
            _ => {
                let mut parts: Vec<Value> = Vec::new();
                if !turn.text.is_empty() {
                    parts.push(json!({ "text": turn.text }));
                }
                for record in &turn.calls {
                    parts.push(json!({
                        "functionCall": {
                            "name": record.call.name,
                            "args": record.call.args,
                        }
                    }));
                }
                if !parts.is_empty() {
                    contents.push(json!({ "role": "model", "parts": parts }));
                }
                for record in &turn.calls {
                    contents.push(json!({
                        "role": "user",
                        "parts": [{
                            "functionResponse": {
                                "name": record.call.name,
                                "response": { "content": record.output },
                            }
                        }]
                    }));
                }
            }
        }
    }
    let mut body = json!({ "contents": contents });
    if let Some(system) = &req.system {
        body["systemInstruction"] = json!({ "parts": [{ "text": system }] });
    }
    if !req.tools.is_empty() {
        body["tools"] = json!([{
            "functionDeclarations": req.tools.iter().map(|t| json!({
                "name": t.name,
                "description": t.description,
                "parameters": t.parameters,
            })).collect::<Vec<_>>()
        }]);
    }
    body
}

// ---------- SSE dispatch ----------

struct DispatchState {
    chat_calls: HashMap<i64, (String, String, String)>,
    anthropic_blocks: HashMap<i64, (String, String, String)>,
    saw_tools: bool,
    usage: Usage,
    finish: Option<String>,
}

impl DispatchState {
    fn new() -> Self {
        Self {
            chat_calls: HashMap::new(),
            anthropic_blocks: HashMap::new(),
            saw_tools: false,
            usage: Usage::default(),
            finish: None,
        }
    }
}

fn parse_args(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str(raw).unwrap_or_else(|_| json!({ "_raw": raw }))
}

async fn emit(tx: &mpsc::Sender<LlmEvent>, event: LlmEvent) -> bool {
    tx.send(event).await.is_ok()
}

#[allow(clippy::too_many_arguments)]
async fn dispatch(
    mode: &Mode,
    value: &Value,
    state: &mut DispatchState,
    tx: &mpsc::Sender<LlmEvent>,
) -> bool {
    let event_type = value.get("type").and_then(Value::as_str).unwrap_or("");
    let alive = match mode {
        Mode::Codex => match event_type {
            "response.output_text.delta" => {
                emit(tx, LlmEvent::TextDelta(value["delta"].as_str().unwrap_or("").to_string())).await
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                emit(tx, LlmEvent::ReasoningDelta(value["delta"].as_str().unwrap_or("").to_string())).await
            }
            "response.output_item.done" => {
                let item = &value["item"];
                if item["type"] == json!("function_call") {
                    state.saw_tools = true;
                    let call = ToolCall {
                        call_id: item["call_id"].as_str().unwrap_or("").to_string(),
                        name: item["name"].as_str().unwrap_or("").to_string(),
                        args: parse_args(item["arguments"].as_str().unwrap_or("")),
                    };
                    emit(tx, LlmEvent::ToolCall(call)).await
                } else {
                    true
                }
            }
            "response.completed" => {
                if let Some(usage) = value.get("response").and_then(|r| r.get("usage")) {
                    state.usage = Usage {
                        input: usage["input_tokens"].as_i64().unwrap_or(0),
                        output: usage["output_tokens"].as_i64().unwrap_or(0),
                        reasoning: usage["output_tokens_details"]["reasoning_tokens"].as_i64().unwrap_or(0),
                        cache_read: usage["input_tokens_details"]["cached_tokens"].as_i64().unwrap_or(0),
                    };
                }
                emit(tx, LlmEvent::Usage(state.usage.clone())).await
                    && emit(
                        tx,
                        LlmEvent::Done {
                            finish: if state.saw_tools { "tool-calls".into() } else { "stop".into() },
                        },
                    )
                    .await
            }
            "response.incomplete" => {
                emit(tx, LlmEvent::Usage(state.usage.clone())).await
                    && emit(tx, LlmEvent::Done { finish: "length".into() }).await
            }
            "error" => {
                let message = value
                    .get("message")
                    .or_else(|| value.get("error").and_then(|e| e.get("message")))
                    .and_then(Value::as_str)
                    .unwrap_or("stream error")
                    .to_string();
                emit(tx, LlmEvent::Error { message, status: None }).await
            }
            _ => true,
        },
        Mode::OpenAiChat { .. } => {
            if let Some(usage) = value.get("usage").filter(|u| !u.is_null()) {
                state.usage = Usage {
                    input: usage["prompt_tokens"].as_i64().unwrap_or(0),
                    output: usage["completion_tokens"].as_i64().unwrap_or(0),
                    reasoning: usage["completion_tokens_details"]["reasoning_tokens"].as_i64().unwrap_or(0),
                    cache_read: usage["prompt_tokens_details"]["cached_tokens"].as_i64().unwrap_or(0),
                };
                return true;
            }
            let Some(choice) = value.get("choices").and_then(|c| c.get(0)) else {
                return true;
            };
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                state.finish = Some(reason.to_string());
            }
            let delta = &choice["delta"];
            if let Some(text) = delta.get("content").and_then(Value::as_str) {
                if !text.is_empty() && !emit(tx, LlmEvent::TextDelta(text.to_string())).await {
                    return false;
                }
            }
            if let Some(reasoning) = delta.get("reasoning_content").and_then(Value::as_str) {
                if !reasoning.is_empty() && !emit(tx, LlmEvent::ReasoningDelta(reasoning.to_string())).await {
                    return false;
                }
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let index = call["index"].as_i64().unwrap_or(0);
                    let entry = state.chat_calls.entry(index).or_insert_with(|| (String::new(), String::new(), String::new()));
                    if let Some(id) = call["id"].as_str() {
                        entry.0 = id.to_string();
                    }
                    if let Some(name) = call["function"]["name"].as_str() {
                        entry.1 = name.to_string();
                    }
                    if let Some(args) = call["function"]["arguments"].as_str() {
                        entry.2.push_str(args);
                    }
                }
            }
            true
        }
        Mode::Anthropic => match event_type {
            "content_block_start" => {
                let block = &value["content_block"];
                if block["type"] == json!("tool_use") {
                    let index = value["index"].as_i64().unwrap_or(0);
                    state.anthropic_blocks.insert(
                        index,
                        (
                            block["id"].as_str().unwrap_or("").to_string(),
                            block["name"].as_str().unwrap_or("").to_string(),
                            String::new(),
                        ),
                    );
                }
                true
            }
            "content_block_delta" => {
                let delta = &value["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => emit(tx, LlmEvent::TextDelta(delta["text"].as_str().unwrap_or("").to_string())).await,
                    Some("thinking_delta") => {
                        emit(tx, LlmEvent::ReasoningDelta(delta["thinking"].as_str().unwrap_or("").to_string())).await
                    }
                    Some("input_json_delta") => {
                        let index = value["index"].as_i64().unwrap_or(0);
                        if let Some(entry) = state.anthropic_blocks.get_mut(&index) {
                            entry.2.push_str(delta["partial_json"].as_str().unwrap_or(""));
                        }
                        true
                    }
                    _ => true,
                }
            }
            "message_start" => {
                if let Some(usage) = value.get("message").and_then(|m| m.get("usage")) {
                    state.usage.input = usage["input_tokens"].as_i64().unwrap_or(0);
                    state.usage.cache_read = usage["cache_read_input_tokens"].as_i64().unwrap_or(0);
                }
                true
            }
            "message_delta" => {
                if let Some(reason) = value["delta"]["stop_reason"].as_str() {
                    state.finish = Some(reason.to_string());
                }
                if let Some(output) = value["usage"]["output_tokens"].as_i64() {
                    state.usage.output = output;
                }
                true
            }
            "message_stop" => {
                let mut calls: Vec<(i64, (String, String, String))> = state.anthropic_blocks.drain().collect();
                calls.sort_by_key(|(index, _)| *index);
                let had = !calls.is_empty();
                for (_, (call_id, name, args)) in calls {
                    state.saw_tools = true;
                    let call = ToolCall { call_id, name, args: parse_args(&args) };
                    if !emit(tx, LlmEvent::ToolCall(call)).await {
                        return false;
                    }
                }
                let finish = match state.finish.as_deref() {
                    Some("tool_use") => "tool-calls",
                    Some("max_tokens") => "length",
                    _ => if had { "tool-calls" } else { "stop" },
                };
                emit(tx, LlmEvent::Usage(state.usage.clone())).await
                    && emit(tx, LlmEvent::Done { finish: finish.to_string() }).await
            }
            "error" => {
                let message = value["error"]["message"].as_str().unwrap_or("anthropic stream error").to_string();
                emit(tx, LlmEvent::Error { message, status: None }).await
            }
            _ => true,
        },
        Mode::Gemini => {
            if let Some(meta) = value.get("usageMetadata") {
                state.usage = Usage {
                    input: meta["promptTokenCount"].as_i64().unwrap_or(0),
                    output: meta["candidatesTokenCount"].as_i64().unwrap_or(0),
                    reasoning: meta["thoughtsTokenCount"].as_i64().unwrap_or(0),
                    cache_read: 0,
                };
            }
            let Some(candidate) = value.get("candidates").and_then(|c| c.get(0)) else {
                return true;
            };
            if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                state.finish = Some(reason.to_string());
            }
            if let Some(parts) = candidate.get("content").and_then(|c| c.get("parts")).and_then(Value::as_array) {
                for part in parts {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        if !text.is_empty() && !emit(tx, LlmEvent::TextDelta(text.to_string())).await {
                            return false;
                        }
                    }
                    if let Some(call) = part.get("functionCall") {
                        state.saw_tools = true;
                        let id = format!("call_{}", crate::ids::ascending());
                        let tool = ToolCall {
                            call_id: call["id"].as_str().filter(|s| !s.is_empty()).unwrap_or(&id).to_string(),
                            name: call["name"].as_str().unwrap_or("").to_string(),
                            args: call["args"].clone(),
                        };
                        if !emit(tx, LlmEvent::ToolCall(tool)).await {
                            return false;
                        }
                    }
                }
            }
            true
        }
    };
    alive
}

/// Flushes accumulated chat-completions tool calls when the stream ends without an explicit marker.
fn finalize_openai_chat(state: &mut DispatchState) -> Vec<LlmEvent> {
    let mut calls: Vec<(i64, (String, String, String))> = state.chat_calls.drain().collect();
    calls.sort_by_key(|(index, _)| *index);
    let mut events = Vec::new();
    for (_, (call_id, name, args)) in calls {
        events.push(LlmEvent::ToolCall(ToolCall { call_id, name, args: parse_args(&args) }));
    }
    let finish = match state.finish.as_deref() {
        Some("tool_calls") => "tool-calls",
        Some("length") => "length",
        Some("abort") | Some("content_filter") => "error",
        _ => "stop",
    };
    events.push(LlmEvent::Usage(state.usage.clone()));
    events.push(LlmEvent::Done { finish: finish.to_string() });
    events
}

fn finalize_gemini(state: &mut DispatchState) -> Vec<LlmEvent> {
    let finish = match state.finish.as_deref() {
        Some("MAX_TOKENS") => "length",
        Some("STOP") => if state.saw_tools { "tool-calls" } else { "stop" },
        _ => if state.saw_tools { "tool-calls" } else { "stop" },
    };
    vec![LlmEvent::Usage(state.usage.clone()), LlmEvent::Done { finish: finish.to_string() }]
}

pub async fn stream_completion(
    client: &reqwest::Client,
    auth: &Auth,
    request: &CompletionRequest,
    cancel: Arc<AtomicBool>,
    tx: mpsc::Sender<LlmEvent>,
) {
    let mode = Mode::from(auth);
    let (url, headers, body) = match (&mode, auth) {
        (Mode::Codex, Auth::Codex { access, account_id, session_id }) => {
            let mut headers = vec![
                ("authorization".to_string(), format!("Bearer {access}")),
                ("accept".to_string(), "text/event-stream".to_string()),
                ("originator".to_string(), "opencode".to_string()),
                ("session-id".to_string(), session_id.clone().unwrap_or_default()),
                ("beta".to_string(), "responses=experimental".to_string()),
            ];
            if let Some(account) = account_id {
                headers.push(("chatgpt-account-id".to_string(), account.clone()));
            }
            (format!("{CODEX_BASE_URL}/responses"), headers, codex_body(request))
        }
        (Mode::OpenAiChat { base }, Auth::OpenAiKey { key })
        | (Mode::OpenAiChat { base }, Auth::OpenRouterKey { key })
        | (Mode::OpenAiChat { base }, Auth::OpenAiCompatible { key, .. }) => {
            let headers = vec![
                ("authorization".to_string(), format!("Bearer {key}")),
                ("accept".to_string(), "text/event-stream".to_string()),
            ];
            (format!("{base}/chat/completions"), headers, chat_body(request))
        }
        (Mode::Anthropic, Auth::AnthropicKey { key }) => {
            let headers = vec![
                ("x-api-key".to_string(), key.clone()),
                ("anthropic-version".to_string(), "2023-06-01".to_string()),
                ("accept".to_string(), "text/event-stream".to_string()),
            ];
            ("https://api.anthropic.com/v1/messages".to_string(), headers, anthropic_body(request))
        }
        (Mode::Gemini, Auth::GeminiKey { key }) => {
            let headers = vec![("x-goog-api-key".to_string(), key.clone())];
            let model = &request.model;
            (format!("https://generativelanguage.googleapis.com/v1beta/models/{model}:streamGenerateContent?alt=sse"), headers, gemini_body(request))
        }
        _ => {
            let _ = emit(&tx, LlmEvent::Error { message: "unsupported auth/mode combination".into(), status: None }).await;
            return;
        }
    };

    let mut builder = client
        .post(&url)
        .header("content-type", "application/json")
        .header("user-agent", crate::openai::USER_AGENT);
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    let response = match builder.json(&body).send().await {
        Ok(response) => response,
        Err(err) => {
            let _ = emit(&tx, LlmEvent::Error { message: format!("request failed: {err}"), status: None }).await;
            return;
        }
    };
    let status = response.status();
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        let trimmed: String = text.chars().take(1200).collect();
        let _ = emit(&tx, LlmEvent::Error { message: trimmed, status: Some(status.as_u16()) }).await;
        return;
    }

    let mut state = DispatchState::new();
    let mut buffer = String::new();
    let mut stream = response.bytes_stream();
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = emit(&tx, LlmEvent::Done { finish: "interrupted".into() }).await;
            return;
        }
        let chunk = match stream.next().await {
            Some(Ok(chunk)) => chunk,
            Some(Err(err)) => {
                let _ = emit(&tx, LlmEvent::Error { message: format!("stream read failed: {err}"), status: None }).await;
                return;
            }
            None => break,
        };
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(newline) = buffer.find('\n') {
            let line = buffer[..newline].trim_end_matches('\r').to_string();
            buffer.drain(..newline + 1);
            let Some(data) = line.strip_prefix("data:") else { continue };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(data) else { continue };
            if !dispatch(&mode, &value, &mut state, &tx).await {
                return;
            }
        }
    }
    let events = match mode {
        Mode::Codex => Vec::new(),
        Mode::OpenAiChat { .. } => finalize_openai_chat(&mut state),
        Mode::Anthropic => Vec::new(),
        Mode::Gemini => finalize_gemini(&mut state),
    };
    for event in events {
        if !emit(&tx, event).await {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_request() -> CompletionRequest {
        CompletionRequest {
            model: "gpt-5.4".into(),
            variant: None,
            system: Some("You are helpful".into()),
            turns: vec![
                Turn { role: "user".into(), text: "hi".into(), calls: vec![] },
                Turn {
                    role: "assistant".into(),
                    text: "running".into(),
                    calls: vec![ToolRecord {
                        call: ToolCall { call_id: "c1".into(), name: "read".into(), args: json!({ "path": "a.txt" }) },
                        output: "contents".into(),
                        is_error: false,
                    }],
                },
                Turn { role: "user".into(), text: "again".into(), calls: vec![] },
            ],
            tools: vec![ToolSpec { name: "read", description: "read", parameters: json!({ "type": "object" }) }],
        }
    }

    #[test]
    fn codex_body_encodes_function_calls_and_no_output_limit() {
        let body = codex_body(&sample_request());
        assert_eq!(body["stream"], json!(true));
        assert!(body.get("max_output_tokens").is_none());
        assert!(body.get("max_tokens").is_none());
        let input = body["input"].as_array().unwrap();
        assert!(input.iter().any(|i| i["type"] == json!("function_call") && i["call_id"] == json!("c1")));
        assert!(input.iter().any(|i| i["type"] == json!("function_call_output") && i["output"] == json!("contents")));
        assert_eq!(body["tools"][0]["name"], json!("read"));
    }

    #[test]
    fn anthropic_body_pairs_tool_use_with_tool_result() {
        let body = anthropic_body(&sample_request());
        let messages = body["messages"].as_array().unwrap();
        let assistant = messages.iter().find(|m| m["role"] == json!("assistant")).unwrap();
        assert!(assistant["content"].as_array().unwrap().iter().any(|b| b["type"] == json!("tool_use")));
        let user = messages.iter().find(|m| {
            m["content"].as_array().map(|c| c.iter().any(|b| b["type"] == json!("tool_result"))).unwrap_or(false)
        });
        assert!(user.is_some());
        assert_eq!(body["max_tokens"], json!(16000));
    }

    #[test]
    fn chat_body_matches_tool_call_shape() {
        let body = chat_body(&sample_request());
        let messages = body["messages"].as_array().unwrap();
        let assistant = messages.iter().find(|m| m.get("tool_calls").is_some()).unwrap();
        assert_eq!(assistant["tool_calls"][0]["function"]["name"], json!("read"));
        let tool = messages.iter().find(|m| m["role"] == json!("tool")).unwrap();
        assert_eq!(tool["tool_call_id"], json!("c1"));
    }

    #[test]
    fn gemini_body_uses_function_response() {
        let body = gemini_body(&sample_request());
        let contents = body["contents"].as_array().unwrap();
        assert!(contents.iter().any(|c| c["parts"][0].get("functionResponse").is_some()));
    }

    #[test]
    fn dispatch_codex_completed_emits_usage_and_done() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let (tx, mut rx) = mpsc::channel(8);
            let mut state = DispatchState::new();
            let value = json!({
                "type": "response.completed",
                "response": { "usage": { "input_tokens": 10, "output_tokens": 4, "output_tokens_details": { "reasoning_tokens": 2 }, "input_tokens_details": { "cached_tokens": 3 } } }
            });
            assert!(dispatch(&Mode::Codex, &value, &mut state, &tx).await);
            drop(tx);
            let mut kinds = Vec::new();
            while let Some(event) = rx.recv().await {
                match event {
                    LlmEvent::Usage(usage) => kinds.push(format!("usage:{}:{}:{}:{}", usage.input, usage.output, usage.reasoning, usage.cache_read)),
                    LlmEvent::Done { finish } => kinds.push(format!("done:{finish}")),
                    _ => {}
                }
            }
            assert_eq!(kinds, vec!["usage:10:4:2:3".to_string(), "done:stop".to_string()]);
        });
    }
}
