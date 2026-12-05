use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, Mutex};

use crate::openai::{self, DevicePoll};
use crate::{DbHandle, EventSink};

const ATTEMPT_TTL_MS: f64 = 10.0 * 60.0 * 1000.0;

#[derive(Clone, Debug)]
pub enum AttemptStatus {
    Pending,
    Complete,
    Failed(String),
    Expired,
}

#[allow(dead_code)]
struct Attempt {
    integration_id: String,
    method_id: String,
    created: f64,
    expires: f64,
    url: String,
    instructions: String,
    paste: bool,
    status: AttemptStatus,
    state: Option<String>,
    code_tx: Option<mpsc::Sender<Result<String, String>>>,
    cancel_tx: Option<oneshot::Sender<()>>,
}

/// Tracks OAuth attempts and drives the OpenAI Codex flows from
/// packages/core/src/plugin/provider/openai.ts: the browser PKCE flow with a
/// localhost:1455 (fallback 1457) callback server, and device-code polling.
#[derive(Clone)]
pub struct OauthManager {
    attempts: Arc<Mutex<HashMap<String, Attempt>>>,
    db: DbHandle,
    sink: EventSink,
    http: reqwest::Client,
}

fn success_page(title: &str) -> String {
    format!(
        "<html><body style=\"font-family:sans-serif;text-align:center;padding-top:80px\">\
         <h1>{title}</h1><p>You can close this window.</p></body></html>"
    )
}

/// Binds the callback port the way listen() in the OpenAI plugin does:
/// try 1455, on EADDRINUSE ask the holder to /cancel, wait, retry up to 10
/// attempts, then fall back to 1457 with 10 more attempts.
async fn bind_callback_port() -> Result<(TcpListener, u16)> {
    async fn attempt(listener_port: u16) -> std::io::Result<TcpListener> {
        TcpListener::bind(("127.0.0.1", listener_port)).await
    }
    for port in [openai::CALLBACK_PORT, openai::CALLBACK_FALLBACK_PORT] {
        let mut tries = openai::CALLBACK_BIND_ATTEMPTS;
        loop {
            match attempt(port).await {
                Ok(listener) => return Ok((listener, port)),
                Err(err) => {
                    let in_use = err.kind() == std::io::ErrorKind::AddrInUse
                        || err.to_string().contains("address in use")
                        || err.raw_os_error() == Some(10048);
                    if !in_use || tries <= 1 {
                        if !in_use {
                            return Err(anyhow!("failed to bind callback port {port}: {err}"));
                        }
                        break;
                    }
                    tries -= 1;
                    let client = reqwest::Client::new();
                    let _ = client
                        .get(format!("http://localhost:{port}/cancel"))
                        .timeout(std::time::Duration::from_secs(2))
                        .send()
                        .await;
                    tokio::time::sleep(std::time::Duration::from_millis(openai::CALLBACK_BIND_RETRY_DELAY_MS)).await;
                }
            }
        }
    }
    Err(anyhow!(
        "OpenAI browser login needs local port {} or {}, but both are already in use.",
        openai::CALLBACK_PORT,
        openai::CALLBACK_FALLBACK_PORT
    ))
}

impl OauthManager {
    pub fn new(db: DbHandle, sink: EventSink) -> Self {
        Self {
            attempts: Arc::new(Mutex::new(HashMap::new())),
            db,
            sink,
            http: reqwest::Client::new(),
        }
    }

    pub async fn begin(&self, integration_id: &str, method_id: &str, label: Option<String>) -> Result<Value> {
        match integration_id {
            "openai" => match method_id {
                openai::BROWSER_METHOD_ID => self.begin_browser(label).await,
                openai::HEADLESS_METHOD_ID => self.begin_headless(label).await,
                other => Err(anyhow!("Unknown OAuth method: {other}")),
            },
            "opencode" => match method_id {
                crate::catalog::OPENCODE_CONSOLE_METHOD_ID => self.begin_opencode_device(label).await,
                other => Err(anyhow!("Unknown OAuth method for OpenCode Console: {other}")),
            },
            other => Err(anyhow!("OAuth is not implemented for integration: {other}")),
        }
    }

    fn attempt_json(a: &Attempt, id: &str) -> Value {
        let mut value = json!({
            "attemptID": id,
            "url": a.url,
            "instructions": a.instructions,
            "mode": "auto",
            "time": { "created": a.created, "expires": a.expires },
        });
        if a.paste {
            value["paste"] = json!(true);
        }
        value
    }

    async fn begin_browser(&self, label: Option<String>) -> Result<Value> {
        let pkce = openai::generate_pkce();
        let state = openai::random_state();
        let id = format!("con_{}", crate::ids::ascending());
        let created = crate::now_ms();
        let expires = created + ATTEMPT_TTL_MS;

        let (code_tx, code_rx) = mpsc::channel::<Result<String, String>>(4);
        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
        let (ready_tx, ready_rx) = oneshot::channel::<Result<String>>();

        // Callback server task; reports the bound redirect URI back.
        {
            let state = state.clone();
            let code_tx = code_tx.clone();
            tokio::spawn(async move {
                let (listener, port) = match bind_callback_port().await {
                    Ok(bound) => bound,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(format!("http://localhost:{port}/auth/callback")));
                let mut cancel_rx = cancel_rx;
                loop {
                    let (mut socket, _) = tokio::select! {
                        accept = listener.accept() => match accept {
                            Ok(conn) => conn,
                            Err(_) => continue,
                        },
                        _ = &mut cancel_rx => return,
                    };
                    let mut buf = [0u8; 8192];
                    let n = match socket.read(&mut buf).await {
                        Ok(n) => n,
                        Err(_) => continue,
                    };
                    let request = String::from_utf8_lossy(&buf[..n]);
                    let first_line = request.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    parts.next();
                    let target = parts.next().unwrap_or("/");
                    let url = url::Url::parse(&format!("http://localhost{target}")).ok();
                    let path = url.as_ref().map(|u| u.path().to_string()).unwrap_or_else(|| target.to_string());

                    if path == "/cancel" {
                        let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        let _ = code_tx.send(Err("cancelled".into())).await;
                        return;
                    }
                    if path != "/auth/callback" {
                        let _ = socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        continue;
                    }
                    let params: HashMap<String, String> = url
                        .as_ref()
                        .map(|u| u.query_pairs().map(|(k, v)| (k.to_string(), v.to_string())).collect())
                        .unwrap_or_default();
                    let error = params.get("error_description").or_else(|| params.get("error")).cloned();
                    let code = params.get("code").cloned();
                    let state_ok = params.get("state").map(|s| s == &state).unwrap_or(false);
                    if let Some(error) = error {
                        let body = success_page(&format!("Authorization failed: {error}"));
                        let response = format!(
                            "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                        let _ = code_tx.send(Err(error)).await;
                        return;
                    }
                    let (status, message) = match &code {
                        Some(code) if state_ok => (200, Ok(code.clone())),
                        Some(_) => (400, Err("Invalid OAuth state".to_string())),
                        None => (400, Err("Missing authorization code".to_string())),
                    };
                    let body = match &message {
                        Ok(_) => success_page("ChatGPT authorization complete"),
                        Err(err) => success_page(&format!("Authorization failed: {err}")),
                    };
                    let reason = if status == 200 { "OK" } else { "Bad Request" };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = code_tx.send(message).await;
                    return;
                }
            });
        }

        let redirect = ready_rx.await.map_err(|_| anyhow!("callback server task died"))??;
        let url = openai::authorize_url(&redirect, &pkce.challenge, &state);

        {
            let mut attempts = self.attempts.lock().await;
            let attempt = Attempt {
                integration_id: "openai".into(),
                method_id: openai::BROWSER_METHOD_ID.into(),
                created,
                expires,
                url: url.clone(),
                instructions: "Complete authorization in your browser. This window will close automatically.".into(),
                paste: true,
                status: AttemptStatus::Pending,
                state: Some(state),
                code_tx: Some(code_tx),
                cancel_tx: Some(cancel_tx),
            };
            attempts.insert(id.clone(), attempt);
        }

        self.spawn_completion(id.clone(), pkce.verifier, redirect, label, code_rx);
        let attempts = self.attempts.lock().await;
        let attempt = attempts.get(&id).ok_or_else(|| anyhow!("attempt vanished"))?;
        Ok(Self::attempt_json(attempt, &id))
    }

    async fn begin_headless(&self, label: Option<String>) -> Result<Value> {
        let device = openai::device_usercode(&self.http).await?;
        let interval_ms = (device.interval.parse::<u64>().unwrap_or(5).max(1) * 1000) + openai::POLLING_SAFETY_MARGIN_MS;
        let id = format!("con_{}", crate::ids::ascending());
        let created = crate::now_ms();
        let expires = created + ATTEMPT_TTL_MS;
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();

        {
            let mut attempts = self.attempts.lock().await;
            attempts.insert(
                id.clone(),
                Attempt {
                    integration_id: "openai".into(),
                    method_id: openai::HEADLESS_METHOD_ID.into(),
                    created,
                    expires,
                    url: format!("{}/codex/device", openai::ISSUER),
                    instructions: format!("Enter code: {}", device.user_code),
                    paste: false,
                    status: AttemptStatus::Pending,
                    state: None,
                    code_tx: None,
                    cancel_tx: Some(cancel_tx),
                },
            );
        }

        let manager = self.clone();
        let attempt_id = id.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut cancel_rx => return,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(interval_ms)) => {}
                }
                match openai::device_token(&manager.http, &device.device_auth_id, &device.user_code).await {
                    Ok(DevicePoll::Pending) => continue,
                    Ok(DevicePoll::Failed(message)) => {
                        manager.set_status(&attempt_id, AttemptStatus::Failed(message)).await;
                        return;
                    }
                    Err(err) => {
                        manager.set_status(&attempt_id, AttemptStatus::Failed(err.to_string())).await;
                        return;
                    }
                    Ok(DevicePoll::Ready(token)) => {
                        match openai::exchange_code(
                            &manager.http,
                            &token.authorization_code,
                            &format!("{}/deviceauth/callback", openai::ISSUER),
                            &token.code_verifier,
                        )
                        .await
                        {
                            Ok(tokens) => {
                                if let Err(err) = manager
                                    .store_credential(&attempt_id, openai::HEADLESS_METHOD_ID, &tokens, label)
                                    .await
                                {
                                    manager.set_status(&attempt_id, AttemptStatus::Failed(err.to_string())).await;
                                }
                            }
                            Err(err) => {
                                manager.set_status(&attempt_id, AttemptStatus::Failed(err.to_string())).await;
                            }
                        }
                        return;
                    }
                }
            }
        });

        let attempts = self.attempts.lock().await;
        let attempt = attempts.get(&id).ok_or_else(|| anyhow!("attempt vanished"))?;
        Ok(Self::attempt_json(attempt, &id))
    }

    async fn begin_opencode_device(&self, label: Option<String>) -> Result<Value> {
        let server = crate::catalog::OPENCODE_CONSOLE_SERVER;
        let res = self
            .http
            .post(format!("{server}/auth/device/code"))
            .header("Accept", "application/json")
            .json(&json!({ "client_id": "opencode-cli", "supports_org_scope": true }))
            .send()
            .await?;
        if !res.status().is_success() {
            let status = res.status();
            let text = res.text().await.unwrap_or_default();
            return Err(anyhow!("OpenCode Console device code request failed ({status}): {text}"));
        }
        let device: Value = res.json().await?;
        let device_code = device["device_code"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing device_code"))?
            .to_string();
        let user_code = device["user_code"].as_str().unwrap_or("").to_string();
        let verification_uri = device["verification_uri_complete"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing verification_uri_complete"))?
            .to_string();
        let interval_sec = device["interval"].as_u64().unwrap_or(5).max(1);

        let id = format!("con_{}", crate::ids::ascending());
        let created = crate::now_ms();
        let expires = created + ATTEMPT_TTL_MS;
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();

        {
            let mut attempts = self.attempts.lock().await;
            attempts.insert(
                id.clone(),
                Attempt {
                    integration_id: "opencode".into(),
                    method_id: crate::catalog::OPENCODE_CONSOLE_METHOD_ID.into(),
                    created,
                    expires,
                    url: verification_uri,
                    instructions: format!("Enter code: {user_code}"),
                    paste: false,
                    status: AttemptStatus::Pending,
                    state: None,
                    code_tx: None,
                    cancel_tx: Some(cancel_tx),
                },
            );
        }

        let manager = self.clone();
        let attempt_id = id.clone();
        tokio::spawn(async move {
            let mut wait_ms = interval_sec * 1000;
            loop {
                tokio::select! {
                    _ = &mut cancel_rx => return,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(wait_ms)) => {}
                }
                let res = manager
                    .http
                    .post(format!("{server}/auth/device/token"))
                    .header("Accept", "application/json")
                    .json(&json!({
                        "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
                        "device_code": device_code,
                        "client_id": "opencode-cli",
                    }))
                    .send()
                    .await;
                let body: Value = match res {
                    Ok(r) => match r.json().await {
                        Ok(v) => v,
                        Err(e) => {
                            manager.set_status(&attempt_id, AttemptStatus::Failed(e.to_string())).await;
                            return;
                        }
                    },
                    Err(e) => {
                        manager.set_status(&attempt_id, AttemptStatus::Failed(e.to_string())).await;
                        return;
                    }
                };
                if let Some(access) = body.get("access_token").and_then(|v| v.as_str()) {
                    let refresh = body["refresh_token"].as_str().unwrap_or("").to_string();
                    let expires_in = body["expires_in"].as_f64().unwrap_or(3600.0);
                    let org_hint = body.get("org_id").and_then(|v| v.as_str()).map(str::to_string);

                    let user_val = manager
                        .http
                        .get(format!("{server}/api/user"))
                        .bearer_auth(access)
                        .send()
                        .await
                        .ok()
                        .and_then(|r| if r.status().is_success() { Some(r) } else { None });
                    let user_json = match user_val {
                        Some(r) => r.json::<Value>().await.unwrap_or_else(|_| json!({})),
                        None => json!({}),
                    };
                    let orgs_val = manager
                        .http
                        .get(format!("{server}/api/orgs"))
                        .bearer_auth(access)
                        .send()
                        .await
                        .ok()
                        .and_then(|r| if r.status().is_success() { Some(r) } else { None });
                    let orgs_json = match orgs_val {
                        Some(r) => r.json::<Value>().await.unwrap_or_else(|_| json!([])),
                        None => json!([]),
                    };
                    let org = orgs_json.as_array().and_then(|arr| {
                        if let Some(ref oid) = org_hint {
                            arr.iter().find(|o| o["id"].as_str() == Some(oid.as_str()))
                        } else {
                            arr.first()
                        }
                    });
                    let org_id = org.and_then(|o| o["id"].as_str()).or(org_hint.as_deref());
                    let org_name = org.and_then(|o| o["name"].as_str()).or(org_id);
                    let default_label = org_name
                        .map(str::to_string)
                        .or_else(|| user_json["email"].as_str().map(str::to_string))
                        .unwrap_or_else(|| "OpenCode Console".to_string());

                    let value = json!({
                        "type": "oauth",
                        "methodID": crate::catalog::OPENCODE_CONSOLE_METHOD_ID,
                        "access": access,
                        "refresh": refresh,
                        "expires": crate::now_ms() + expires_in * 1000.0,
                        "metadata": {
                            "server": server,
                            "accountID": user_json.get("id").cloned().unwrap_or(Value::Null),
                            "email": user_json.get("email").cloned().unwrap_or(Value::Null),
                            "orgID": org_id,
                            "orgName": org_name,
                        }
                    });
                    let created_entry = {
                        let db = manager.db.lock().await;
                        db.credential_create(&json!({
                            "integrationID": "opencode",
                            "label": label.unwrap_or(default_label),
                            "value": value,
                        }))
                    };
                    match created_entry {
                        Ok(entry) => {
                            manager.set_status(&attempt_id, AttemptStatus::Complete).await;
                            let credential_id = entry["id"].as_str().unwrap_or_default().to_string();
                            (manager.sink)(crate::event_payload(
                                "credential.updated",
                                json!({ "integrationID": "opencode", "credentialID": credential_id }),
                                None,
                            ));
                            for event_type in ["integration.updated", "provider.updated", "model.updated"] {
                                (manager.sink)(crate::event_payload(event_type, json!({}), None));
                            }
                        }
                        Err(err) => {
                            manager.set_status(&attempt_id, AttemptStatus::Failed(err.to_string())).await;
                        }
                    }
                    return;
                }
                match body["error"].as_str() {
                    Some("authorization_pending") => continue,
                    Some("slow_down") => {
                        wait_ms += 5000;
                        continue;
                    }
                    Some(other) => {
                        manager
                            .set_status(&attempt_id, AttemptStatus::Failed(format!("Device authorization failed: {other}")))
                            .await;
                        return;
                    }
                    None => {
                        manager
                            .set_status(&attempt_id, AttemptStatus::Failed("Unexpected token response".into()))
                            .await;
                        return;
                    }
                }
            }
        });

        let attempts = self.attempts.lock().await;
        let attempt = attempts.get(&id).ok_or_else(|| anyhow!("attempt vanished"))?;
        Ok(Self::attempt_json(attempt, &id))
    }

    fn spawn_completion(
        &self,
        attempt_id: String,
        verifier: String,
        redirect: String,
        label: Option<String>,
        code_rx: mpsc::Receiver<Result<String, String>>,
    ) {
        let manager = self.clone();
        tokio::spawn(async move {
            let deadline = {
                let attempts = manager.attempts.lock().await;
                attempts.get(&attempt_id).map(|a| a.expires).unwrap_or(crate::now_ms())
            };
            let timeout = std::time::Duration::from_millis((deadline - crate::now_ms()).max(0.0) as u64);
            let mut code_rx = code_rx;
            let code = match tokio::time::timeout(timeout, code_rx.recv()).await {
                Ok(Some(Ok(code))) => code,
                Ok(Some(Err(message))) => {
                    manager.set_status(&attempt_id, AttemptStatus::Failed(message)).await;
                    return;
                }
                Ok(None) | Err(_) => {
                    manager.set_status(&attempt_id, AttemptStatus::Expired).await;
                    return;
                }
            };
            match openai::exchange_code(&manager.http, &code, &redirect, &verifier).await {
                Ok(tokens) => {
                    let method = openai::BROWSER_METHOD_ID;
                    if let Err(err) = manager.store_credential(&attempt_id, method, &tokens, label).await {
                        manager.set_status(&attempt_id, AttemptStatus::Failed(err.to_string())).await;
                    }
                }
                Err(err) => manager.set_status(&attempt_id, AttemptStatus::Failed(err.to_string())).await,
            }
        });
    }

    async fn store_credential(&self, attempt_id: &str, method_id: &str, tokens: &openai::TokenResponse, label: Option<String>) -> Result<()> {
        let value = openai::credential_value(method_id, tokens);
        let entry = {
            let db = self.db.lock().await;
            db.credential_create(&json!({
                "integrationID": "openai",
                "label": label.unwrap_or_else(|| "ChatGPT".to_string()),
                "value": value,
            }))?
        };
        self.set_status(attempt_id, AttemptStatus::Complete).await;
        let credential_id = entry["id"].as_str().unwrap_or_default().to_string();
        (self.sink)(crate::event_payload(
            "credential.updated",
            json!({ "integrationID": "openai", "credentialID": credential_id }),
            None,
        ));
        for event_type in ["integration.updated", "provider.updated", "model.updated"] {
            (self.sink)(crate::event_payload(event_type, json!({}), None));
        }
        Ok(())
    }

    async fn set_status(&self, attempt_id: &str, status: AttemptStatus) {
        let mut attempts = self.attempts.lock().await;
        if let Some(attempt) = attempts.get_mut(attempt_id) {
            attempt.status = status;
        }
    }

    /// `POST .../oauth/:attemptID/complete` with `{ code }`: for an automatic
    /// attempt with `paste`, the code is the redirect URL copied from the
    /// browser; the result arrives through the attempt status.
    pub async fn submit(&self, attempt_id: &str, code_or_url: &str) -> Result<()> {
        let code = if code_or_url.starts_with("http://") || code_or_url.starts_with("https://") {
            let url = url::Url::parse(code_or_url).map_err(|_| anyhow!("Invalid redirect URL"))?;
            let params: HashMap<String, String> =
                url.query_pairs().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            if let Some(error) = params.get("error_description").or_else(|| params.get("error")) {
                return Err(anyhow!("{error}"));
            }
            let code = params.get("code").ok_or_else(|| anyhow!("Missing authorization code"))?.clone();
            let state = params.get("state").cloned();
            let attempts = self.attempts.lock().await;
            let attempt = attempts.get(attempt_id).ok_or_else(|| anyhow!("Unknown attempt"))?;
            if let (Some(expected), Some(actual)) = (&attempt.state, &state) {
                if expected != actual {
                    return Err(anyhow!("Invalid OAuth state"));
                }
            }
            code
        } else {
            code_or_url.to_string()
        };

        let mut attempts = self.attempts.lock().await;
        let attempt = attempts.get_mut(attempt_id).ok_or_else(|| anyhow!("Unknown attempt"))?;
        if !matches!(attempt.status, AttemptStatus::Pending) {
            return Err(anyhow!("Attempt is no longer pending"));
        }
        let tx = attempt.code_tx.take().ok_or_else(|| anyhow!("Attempt does not accept a pasted code"))?;
        tx.try_send(Ok(code)).map_err(|_| anyhow!("Attempt already resolved"))?;
        Ok(())
    }

    pub async fn status(&self, attempt_id: &str) -> Result<Option<Value>> {
        let mut attempts = self.attempts.lock().await;
        let Some(attempt) = attempts.get_mut(attempt_id) else {
            return Ok(None);
        };
        let now = crate::now_ms();
        if matches!(attempt.status, AttemptStatus::Pending) && now >= attempt.expires {
            attempt.status = AttemptStatus::Expired;
        }
        let time = json!({ "created": attempt.created, "expires": attempt.expires });
        let value = match &attempt.status {
            AttemptStatus::Pending => json!({ "status": "pending", "time": time }),
            AttemptStatus::Complete => json!({ "status": "complete", "time": time }),
            AttemptStatus::Failed(message) => json!({ "status": "failed", "message": message, "time": time }),
            AttemptStatus::Expired => json!({ "status": "expired", "time": time }),
        };
        Ok(Some(value))
    }

    pub async fn cancel(&self, attempt_id: &str) -> Result<()> {
        let mut attempts = self.attempts.lock().await;
        if let Some(mut attempt) = attempts.remove(attempt_id) {
            attempt.status = AttemptStatus::Failed("cancelled".into());
            if let Some(tx) = attempt.cancel_tx.take() {
                let _ = tx.send(());
            }
            // Dropping the sender ends the completion task once the callback
            // server clone goes away with it.
            attempt.code_tx.take();
        }
        Ok(())
    }

    /// Refreshes a stored OpenAI OAuth credential when it is stale (the
    /// `refresh` registration in the OpenAI plugin), and saves the result.
    pub async fn refresh_openai_credential(&self, credential_id: &str) -> Result<()> {
        let entry = {
            let db = self.db.lock().await;
            db.credential_get(credential_id)?
        };
        let Some(entry) = entry else { return Ok(()) };
        let value = &entry["value"];
        if value["type"] != json!("oauth") {
            return Ok(());
        }
        let expires = value["expires"].as_f64().unwrap_or(0.0);
        let margin = 300_000.0;
        if expires != 0.0 && expires > crate::now_ms() + margin {
            return Ok(());
        }
        let refresh = value["refresh"].as_str().ok_or_else(|| anyhow!("missing refresh token"))?;
        let tokens = openai::refresh_token(&self.http, refresh).await?;
        let method_id = value["methodID"].as_str().unwrap_or(openai::BROWSER_METHOD_ID);
        let mut next = openai::credential_value(method_id, &tokens);
        // Keep the previous metadata when the new tokens carry none, like refresh() does.
        if next.get("metadata").is_none() {
            if let Some(metadata) = value.get("metadata") {
                next["metadata"] = metadata.clone();
            }
        }
        {
            let db = self.db.lock().await;
            db.credential_update_value(credential_id, &next)?;
        }
        (self.sink)(crate::event_payload(
            "credential.updated",
            json!({ "integrationID": entry["integrationID"], "credentialID": credential_id }),
            None,
        ));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn manager() -> OauthManager {
        let db = Arc::new(Mutex::new(Db::open_in_memory().unwrap()));
        OauthManager::new(db, Arc::new(|_| {}))
    }

    #[tokio::test]
    async fn unknown_attempt_status_is_none() {
        let manager = manager();
        assert!(manager.status("con_missing").await.unwrap().is_none());
        manager.cancel("con_missing").await.unwrap();
    }

    #[tokio::test]
    async fn submit_requires_known_attempt() {
        let manager = manager();
        let err = manager.submit("con_missing", "http://localhost:1455/auth/callback?code=abc").await.unwrap_err();
        assert!(err.to_string().contains("Unknown attempt"));
    }
}
