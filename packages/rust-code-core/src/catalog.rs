use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::OnceLock;

use crate::openai;

pub const OPENCODE_CONSOLE_METHOD_ID: &str = "device";
pub const OPENCODE_CONSOLE_SERVER: &str = "https://opencode.ai/console";
pub const OPENCODE_INFERENCE_BASE_URL: &str = "https://opencode.ai/inference/openai/v1";

static RAW_CATALOG_JSON: &str = include_str!("models_catalog.json");

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogCost {
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub output: f64,
    #[serde(default)]
    pub cache_read: f64,
    #[serde(default)]
    pub cache_write: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogLimit {
    #[serde(default = "default_context")]
    pub context: i64,
    #[serde(default = "default_output")]
    pub output: i64,
}

fn default_context() -> i64 {
    128_000
}

fn default_output() -> i64 {
    16_384
}

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogModel {
    pub name: String,
    #[serde(default = "default_true")]
    pub tool_call: bool,
    #[serde(default)]
    pub reasoning: bool,
    #[serde(default)]
    pub attachment: bool,
    pub cost: CatalogCost,
    pub limit: CatalogLimit,
    #[serde(default = "default_status")]
    pub status: String,
}

fn default_true() -> bool {
    true
}

fn default_status() -> String {
    "active".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogProvider {
    pub id: String,
    pub name: String,
    pub npm: String,
    pub api: String,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub models: BTreeMap<String, CatalogModel>,
}

fn catalog() -> &'static [CatalogProvider] {
    static CACHE: OnceLock<Vec<CatalogProvider>> = OnceLock::new();
    CACHE.get_or_init(|| {
        serde_json::from_str::<Vec<CatalogProvider>>(RAW_CATALOG_JSON)
            .expect("embedded models_catalog.json must be valid JSON")
    })
}

pub fn provider_spec(id: &str) -> Option<&'static CatalogProvider> {
    catalog().iter().find(|p| p.id == id)
}

pub fn provider_name(id: &str) -> &str {
    provider_spec(id).map(|p| p.name.as_str()).unwrap_or(id)
}

pub fn openai_compatible_spec(id: &str) -> Option<(&'static str, &'static [String])> {
    provider_spec(id)
        .filter(|p| !p.api.is_empty())
        .map(|p| (p.api.as_str(), p.env.as_slice()))
}

/// The active ChatGPT-plan credential for openai, when one is selected.
pub fn chatgpt_credential<'a>(credentials: &'a [Value]) -> Option<&'a Value> {
    credentials.iter().find(|credential| {
        credential["integrationID"] == json!("openai")
            && credential["active"] == json!(true)
            && credential["value"]["type"] == json!("oauth")
            && matches!(
                credential["value"]["methodID"].as_str(),
                Some(openai::BROWSER_METHOD_ID) | Some(openai::HEADLESS_METHOD_ID)
            )
    })
}

fn has_opencode_auth(credentials: &[Value]) -> bool {
    if std::env::var("OPENCODE_API_KEY").map(|v| !v.is_empty()).unwrap_or(false) {
        return true;
    }
    credentials.iter().any(|c| {
        c["integrationID"] == json!("opencode") && c["active"] == json!(true)
    })
}

fn env_connection(name: &str) -> Option<Value> {
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .map(|_| json!({ "type": "env", "name": name }))
}

fn connections_for(credentials: &[Value], integration_id: &str, env_keys: &[String]) -> Vec<Value> {
    let mut connections: Vec<Value> = credentials
        .iter()
        .filter(|c| c["integrationID"] == json!(integration_id))
        .map(|c| {
            let method = match c["value"]["type"].as_str() {
                Some("oauth") => "oauth",
                Some("external") => "external",
                _ => "key",
            };
            json!({
                "type": "credential",
                "id": c["id"],
                "label": c["label"],
                "method": method,
            })
        })
        .collect();
    for name in env_keys {
        if let Some(connection) = env_connection(name) {
            connections.push(connection);
        }
    }
    connections
}

fn openai_methods() -> Vec<Value> {
    vec![
        json!({ "id": openai::BROWSER_METHOD_ID, "type": "oauth", "label": "Codex browser (legacy)" }),
        json!({ "id": openai::HEADLESS_METHOD_ID, "type": "oauth", "label": "Codex device code (legacy)" }),
        json!({ "type": "key", "label": "API key" }),
    ]
}

fn opencode_methods() -> Vec<Value> {
    vec![
        json!({ "id": OPENCODE_CONSOLE_METHOD_ID, "type": "oauth", "label": "OpenCode account" }),
        json!({ "type": "key", "label": "API key (service account)" }),
    ]
}

fn custom_methods() -> Vec<Value> {
    vec![json!({
        "type": "key",
        "label": "Custom OpenAI-Compatible",
        "form": [
            {
                "key": "baseURL",
                "type": "string",
                "title": "Base URL",
                "placeholder": "https://api.example.com/v1",
                "required": true
            },
            {
                "key": "model",
                "type": "string",
                "title": "Model ID",
                "placeholder": "qwen3-coder-plus",
                "required": true
            }
        ]
    })]
}

/// Integration.Info list for GET /api/integration.
pub fn integrations(credentials: &[Value]) -> Vec<Value> {
    catalog()
        .iter()
        .map(|spec| {
            let methods = match spec.id.as_str() {
                "openai" => openai_methods(),
                "opencode" => opencode_methods(),
                "custom" => custom_methods(),
                _ => vec![json!({ "type": "key", "label": "API key" })],
            };
            json!({
                "id": spec.id,
                "name": spec.name,
                "methods": methods,
                "connections": connections_for(credentials, &spec.id, &spec.env),
            })
        })
        .collect()
}

/// Active/connected Provider.Info list for GET /api/provider.
/// In OpenCode v2, GET /api/provider returns only connected providers
/// (credential or env var, plus `opencode` free-tier public catalog);
/// the full 309-provider catalog is served via GET /api/integration.
pub fn providers(credentials: &[Value]) -> Vec<Value> {
    let chatgpt = chatgpt_credential(credentials);
    let opencode_authed = has_opencode_auth(credentials);
    catalog()
        .iter()
        .filter(|spec| {
            !connections_for(credentials, &spec.id, &spec.env).is_empty() || spec.id == "opencode"
        })
        .map(|spec| provider_info(spec, credentials, chatgpt, opencode_authed))
        .collect()
}

pub fn provider_by_id(id: &str, credentials: &[Value]) -> Option<Value> {
    let chatgpt = chatgpt_credential(credentials);
    let opencode_authed = has_opencode_auth(credentials);
    provider_spec(id).map(|spec| provider_info(spec, credentials, chatgpt, opencode_authed))
}

fn provider_info(
    spec: &CatalogProvider,
    credentials: &[Value],
    chatgpt: Option<&Value>,
    opencode_authed: bool,
) -> Value {
    let connected = !connections_for(credentials, &spec.id, &spec.env).is_empty();
    let activation = if connected || spec.id == "opencode" {
        "enabled"
    } else {
        "auto"
    };
    let mut info = json!({
        "id": spec.id,
        "name": spec.name,
        "activation": activation,
        "package": spec.npm,
        "integrationID": spec.id,
        "headers": {},
        "body": {},
    });
    if spec.id == "opencode" && !opencode_authed {
        info["settings"] = json!({ "apiKey": "public" });
    }
    if spec.id == "openai" {
        if let Some(credential) = chatgpt {
            info["settings"] = json!({
                "transport": "websocket",
                "encoding": "zstd",
                "baseURL": openai::CODEX_BASE_URL,
            });
            let mut headers = json!({
                "originator": "opencode",
                "x-codex-beta-features": "remote_compaction_v2",
            });
            if let Some(account) = credential["value"]["metadata"]["accountID"].as_str() {
                headers["chatgpt-account-id"] = json!(account);
            }
            info["headers"] = headers;
        }
    }
    info
}

fn codex_eligible(api_id: &str) -> bool {
    const DISALLOWED: &[&str] = &["gpt-5.6"];
    if DISALLOWED.contains(&api_id) {
        return false;
    }
    let rest = match api_id.strip_prefix("gpt-") {
        Some(rest) => rest,
        None => return false,
    };
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let mut parts = digits.split('.');
    let major: u32 = match parts.next().and_then(|p| p.parse().ok()) {
        Some(major) => major,
        None => return false,
    };
    let minor: u32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    major > 5 || (major == 5 && minor > 5)
}

fn context_cap(api_id: &str) -> i64 {
    let rest = api_id.strip_prefix("gpt-").unwrap_or("");
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let mut parts = digits.split('.');
    let major: i64 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(99);
    let minor: i64 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    if api_id.contains("-astra") {
        return 272_000;
    }
    if major > 6 || (major == 6 && minor >= 1) {
        500_000
    } else {
        272_000
    }
}

/// Model.Info list for GET /api/model (for connected/active providers).
pub fn models(credentials: &[Value]) -> Vec<Value> {
    let chatgpt = chatgpt_credential(credentials).is_some();
    let opencode_authed = has_opencode_auth(credentials);
    let mut out = Vec::with_capacity(512);
    for spec in catalog() {
        let active_provider =
            !connections_for(credentials, &spec.id, &spec.env).is_empty() || spec.id == "opencode";
        if !active_provider {
            continue;
        }
        for (model_id, m) in &spec.models {
            if spec.id == "openai" && chatgpt && !codex_eligible(model_id) {
                continue;
            }
            if spec.id == "opencode" && !opencode_authed && m.cost.input > 0.0 {
                continue;
            }
            let output = m.limit.output.max(1024);
            let mut context = if spec.id == "openai" {
                context_cap(model_id).max(m.limit.context)
            } else {
                m.limit.context
            };
            let enabled = true;
            let mut input_modalities = vec!["text"];
            if m.attachment {
                input_modalities.push("image");
            }
            let cost = if chatgpt && spec.id == "openai" {
                json!([])
            } else {
                json!([{
                    "input": m.cost.input,
                    "output": m.cost.output,
                    "cache": { "read": m.cost.cache_read, "write": m.cost.cache_write },
                }])
            };
            let mut limit = json!({ "context": context, "output": output });
            if chatgpt && spec.id == "openai" {
                let input = context_cap(model_id);
                context = input + output;
                limit = json!({ "input": input, "context": context, "output": output });
            }
            out.push(json!({
                "id": model_id,
                "modelID": model_id,
                "providerID": spec.id,
                "type": "chat",
                "name": m.name,
                "capabilities": {
                    "tools": m.tool_call,
                    "reasoning": m.reasoning,
                    "input": input_modalities,
                    "output": ["text"]
                },
                "variants": [],
                "time": { "released": 0 },
                "cost": cost,
                "status": m.status,
                "enabled": enabled,
                "limit": limit,
                "headers": {},
                "body": {},
            }));
        }
    }
    for cred in credentials {
        if cred["integrationID"] == json!("custom") {
            if let Some(model_id) = cred["value"]["metadata"]["model"].as_str().filter(|s| !s.is_empty()) {
                out.push(json!({
                    "id": model_id,
                    "modelID": model_id,
                    "providerID": "custom",
                    "type": "chat",
                    "name": model_id,
                    "capabilities": { "tools": true, "input": ["text", "image"], "output": ["text"] },
                    "variants": [],
                    "time": { "released": 0 },
                    "cost": [{ "input": 0.0, "output": 0.0, "cache": { "read": 0.0, "write": 0.0 } }],
                    "status": "active",
                    "enabled": true,
                    "limit": { "context": 200_000, "output": 32_000 },
                    "headers": {},
                    "body": {},
                }));
            }
        }
    }
    out
}

pub fn default_model(credentials: &[Value]) -> Option<Value> {
    let list = models(credentials);
    list.iter()
        .find(|m| m["enabled"] == json!(true))
        .cloned()
        .or_else(|| list.into_iter().next())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn openai_oauth() -> Value {
        json!({
            "id": "cred_1",
            "integrationID": "openai",
            "label": "ChatGPT",
            "active": true,
            "value": {
                "type": "oauth",
                "methodID": "chatgpt-browser",
                "refresh": "rt",
                "access": "at",
                "expires": 0,
                "metadata": { "accountID": "acct_42" },
            },
        })
    }

    #[test]
    fn codex_eligibility_rules() {
        assert!(codex_eligible("gpt-6.1"));
        assert!(codex_eligible("gpt-5.7-codex"));
        assert!(!codex_eligible("gpt-5.6"));
        assert!(!codex_eligible("gpt-5.5"));
        assert!(!codex_eligible("claude-sonnet-4-5"));
    }

    #[test]
    fn provider_shapes_and_codex_overlay() {
        let anonymous = providers(&[]);
        // Without credentials/env vars, only `opencode` public tier is active in /api/provider.
        assert!(anonymous.iter().any(|p| p["id"] == json!("opencode")));
        assert!(!anonymous.iter().any(|p| p["id"] == json!("zerogpu")));
        let opencode = anonymous.iter().find(|p| p["id"] == json!("opencode")).unwrap();
        assert_eq!(opencode["name"], json!("OpenCode"));
        assert_eq!(opencode["activation"], json!("enabled"));
        assert_eq!(opencode["settings"]["apiKey"], json!("public"));

        let relay_cred = json!({
            "id": "cred_relay",
            "integrationID": "codex-relay",
            "label": "Codex Relay",
            "active": true,
            "value": { "type": "key", "key": "sk-test" },
        });
        let with_relay = providers(&[relay_cred]);
        let relay = with_relay.iter().find(|p| p["id"] == json!("codex-relay")).unwrap();
        assert_eq!(relay["name"], json!("Codex Relay"));

        let signed_in = providers(&[openai_oauth()]);
        let openai = signed_in.iter().find(|p| p["id"] == json!("openai")).unwrap();
        assert_eq!(openai["activation"], json!("enabled"));
        assert_eq!(openai["settings"]["baseURL"], json!(openai::CODEX_BASE_URL));
        assert_eq!(openai["settings"]["transport"], json!("websocket"));
        assert_eq!(openai["settings"]["encoding"], json!("zstd"));
        assert_eq!(openai["headers"]["originator"], json!("opencode"));
        assert_eq!(openai["headers"]["chatgpt-account-id"], json!("acct_42"));
    }

    #[test]
    fn model_shapes_with_and_without_chatgpt() {
        let anonymous = models(&[]);
        assert!(!anonymous.is_empty());
        for model in anonymous.iter().take(50) {
            for field in ["id", "modelID", "providerID", "name", "capabilities", "variants", "time", "cost", "status", "limit"] {
                assert!(model.get(field).is_some(), "missing {field}");
            }
            assert!(model["status"].is_string());
        }

        let relay_cred = json!({
            "id": "cred_relay",
            "integrationID": "codex-relay",
            "label": "Codex Relay",
            "active": true,
            "value": { "type": "key", "key": "sk-test" },
        });
        let signed_in = models(&[openai_oauth(), relay_cred]);
        for model in signed_in.iter().filter(|m| m["providerID"] == json!("openai")) {
            assert_eq!(model["cost"], json!([]));
            assert!(codex_eligible(model["id"].as_str().unwrap()));
        }
        assert!(signed_in.iter().any(|m| m["providerID"] == json!("opencode")));
        assert!(signed_in.iter().any(|m| m["providerID"] == json!("codex-relay") && m["id"] == json!("gpt-6.2-astra")));
        assert!(signed_in.iter().any(|m| m["providerID"] == json!("codex-relay") && m["id"] == json!("claude-opus-5-5")));
        assert!(signed_in.iter().any(|m| m["providerID"] == json!("codex-relay") && m["id"] == json!("gemini-4-hydrogen")));
    }

    #[test]
    fn integration_methods_and_connections() {
        let list = integrations(&[openai_oauth()]);
        assert!(list.len() >= 300);
        let openai = list.iter().find(|i| i["id"] == json!("openai")).unwrap();
        let methods = openai["methods"].as_array().unwrap();
        assert!(methods.iter().any(|m| m["id"] == json!("chatgpt-browser") && m["type"] == json!("oauth")));
        assert!(methods.iter().any(|m| m["id"] == json!("chatgpt-headless")));
        assert!(methods.iter().any(|m| m["type"] == json!("key")));

        let opencode = list.iter().find(|i| i["id"] == json!("opencode")).unwrap();
        let oc_methods = opencode["methods"].as_array().unwrap();
        assert!(oc_methods.iter().any(|m| m["id"] == json!("device") && m["type"] == json!("oauth")));
        assert!(oc_methods.iter().any(|m| m["type"] == json!("key")));
        assert!(list.iter().any(|i| i["id"] == json!("codex-relay")));
    }
}
