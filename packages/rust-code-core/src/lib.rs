pub mod catalog;
pub mod db;
pub mod ids;
pub mod llm;
pub mod oauth;
pub mod openai;

use serde_json::{json, Value};

pub type DbHandle = std::sync::Arc<tokio::sync::Mutex<db::Db>>;
pub type EventSink = std::sync::Arc<dyn Fn(Value) + Send + Sync>;

pub fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0)
}

/// Builds an event payload matching the ephemeral event schema in
/// packages/schema/src/event.ts: { id, created, type, data, location? }.
pub fn event_payload(event_type: &str, data: Value, directory: Option<&str>) -> Value {
    let mut payload = json!({
        "id": format!("evt_{}", ids::ascending()),
        "created": now_ms(),
        "type": event_type,
        "data": data,
    });
    if let Some(dir) = directory {
        payload["location"] = json!({ "directory": dir });
    }
    payload
}
