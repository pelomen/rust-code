use crate::AppState;
use axum::{
    extract::{Path as AxPath, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use rust_code_core::now_ms;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

fn resolve(root: &str, raw: &str) -> PathBuf {
    let bytes = raw.as_bytes();
    let drive_abs = bytes.len() > 2 && bytes[1] == b':' && matches!(bytes.get(2), Some(b'/') | Some(b'\\'));
    let cleaned = raw.trim_start_matches('/');
    let candidate = if raw.starts_with('/') || drive_abs || raw.starts_with(r"\\") {
        PathBuf::from(raw)
    } else {
        Path::new(root).join(cleaned.replace('/', std::path::MAIN_SEPARATOR_STR))
    };
    let mut out = PathBuf::new();
    for comp in candidate.components() {
        match comp {
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

// ---------- /api/agent ----------

pub fn agent_info(id: &str, name: &str, description: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "description": description,
        "mode": "primary",
        "hidden": false,
        "request": { "settings": {}, "headers": {}, "body": {} },
        "permissions": [
            { "action": "*", "resource": "*", "effect": "allow" }
        ],
    })
}

fn agents() -> Vec<Value> {
    vec![
        agent_info("build", "build", "The default agent. Executes tools based on configured permissions."),
        agent_info("plan", "plan", "Plan mode. Disallows all edit tools."),
        agent_info("title", "title", "Generates session titles.", ),
    ]
}

pub async fn agent_list(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let mut list = agents();
    for agent in &mut list {
        agent["hidden"] = json!(agent["id"] == "title");
    }
    state.envelope(&query, json!(list)).into_response()
}

pub async fn agent_get(
    State(state): State<Arc<AppState>>,
    AxPath(agent_id): AxPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    match agents().into_iter().find(|a| a["id"] == json!(agent_id)) {
        Some(agent) => state.envelope(&query, agent).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "message": format!("Agent not found: {agent_id}") })),
        )
            .into_response(),
    }
}

// ---------- /api/config ----------

pub async fn config_get() -> Response {
    Json(json!([])).into_response()
}

pub async fn config_shells() -> Response {
    let shells: Vec<Value> = if cfg!(windows) {
        let mut out = vec![
            json!({ "id": "powershell", "name": "PowerShell", "command": "powershell.exe" }),
            json!({ "id": "cmd", "name": "Command Prompt", "command": "cmd.exe" }),
        ];
        if Path::new(r"C:\Program Files\Git\bin\bash.exe").exists() {
            out.push(json!({ "id": "bash", "name": "bash", "command": r"C:\Program Files\Git\bin\bash.exe" }));
        }
        out
    } else {
        vec![
            json!({ "id": "bash", "name": "bash", "command": "/bin/bash" }),
            json!({ "id": "zsh", "name": "zsh", "command": "/bin/zsh" }),
        ]
    };
    Json(json!(shells)).into_response()
}

pub async fn config_update() -> Response {
    (StatusCode::NOT_IMPLEMENTED, Json(json!({ "message": "config update is not supported" }))).into_response()
}

// ---------- /api/fs ----------

pub async fn fs_read(
    State(state): State<Arc<AppState>>,
    AxPath(rel): AxPath<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let directory = state.location_ref(&query);
    let path = resolve(&directory, &rel);
    let Ok(bytes) = std::fs::read(&path) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "message": format!("File not found: {rel}") })),
        )
            .into_response();
    };
    let mtime = std::fs::metadata(&path).ok().and_then(|m| m.modified().ok());
    let etag = mtime.map(|t| {
        let secs = t
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        format!("W/\"{}-{}\"", bytes.len(), secs)
    });
    if let Some(etag) = &etag {
        if let Some(if_none) = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) {
            if if_none.trim() == etag.as_str() {
                return (StatusCode::NOT_MODIFIED, HeaderMap::new()).into_response();
            }
        }
    }
    let mut out = (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/octet-stream")],
        bytes,
    )
        .into_response();
    if let Some(etag) = etag {
        if let Ok(v) = HeaderValue::try_from(&etag) {
            out.headers_mut().insert(header::ETAG, v);
        }
        if let Some(t) = mtime {
            if let Ok(v) = httpdate_format(t) {
                out.headers_mut().insert(header::LAST_MODIFIED, v);
            }
        }
    }
    out
}

fn httpdate_format(t: std::time::SystemTime) -> Result<HeaderValue, ()> {
    // RFC 1123 without pulling another dependency: format the epoch second manually.
    let secs = t.duration_since(std::time::UNIX_EPOCH).map_err(|_| ())?.as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let dow = (days + 4).rem_euclid(7);
    let names = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let text = format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        names[dow as usize],
        d,
        months[m as usize - 1],
        y,
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60
    );
    HeaderValue::try_from(text).map_err(|_| ())
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

pub async fn fs_list(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let directory = state.location_ref(&query);
    let rel = query.get("path").cloned().unwrap_or_default();
    let path = resolve(&directory, &rel);
    let mut entries: Vec<Value> = Vec::new();
    if let Ok(read_dir) = std::fs::read_dir(&path) {
        let mut items: Vec<(PathBuf, bool)> = read_dir
            .flatten()
            .filter_map(|e| {
                let is_dir = e.path().is_dir();
                (!is_dir || !is_ignored(e.file_name().to_string_lossy().as_ref()))
                    .then(|| (e.path(), is_dir))
            })
            .collect();
        items.sort_by_key(|(p, is_dir)| (!*is_dir, p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default()));
        for (p, is_dir) in items {
            entries.push(json!({
                "path": rel_path(&directory, &p),
                "type": if is_dir { "directory" } else { "file" },
            }));
        }
    }
    // Include the parent chain so a listing can navigate upward, per protocol.
    if rel != "/" {
        entries.insert(
            0,
            json!({ "path": rel_path(&directory, &path.parent().map(PathBuf::from).unwrap_or_else(|| path.clone())), "type": "directory" }),
        );
    }
    state.envelope(&query, json!(entries)).into_response()
}

fn is_ignored(name: &str) -> bool {
    matches!(name, ".git" | "node_modules" | "target" | "dist" | ".next" | "__pycache__")
}

pub fn rel_path(root: &str, path: &Path) -> String {
    let prefix = root.replace('\\', "/");
    let full = path.to_string_lossy().replace('\\', "/");
    let prefix = prefix.trim_end_matches('/').to_lowercase();
    match full[..full.len().min(prefix.len())].eq_ignore_ascii_case(&prefix) {
        true => full[prefix.len()..].trim_start_matches('/').to_string(),
        false => full,
    }
}

pub async fn fs_find(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let directory = state.location_ref(&query);
    let needle = query.get("query").cloned().unwrap_or_default().to_lowercase();
    let limit: usize = query.get("limit").and_then(|v| v.parse().ok()).unwrap_or(50);
    let mut hits: Vec<(String, i64)> = Vec::new();
    let root = PathBuf::from(&directory);
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(read_dir) = std::fs::read_dir(&dir) else { continue };
        for entry in read_dir.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if entry.path().is_dir() {
                if !is_ignored(&name) && stack.len() + hits.len() < 5_000 {
                    stack.push(entry.path());
                }
                continue;
            }
            if name.to_lowercase().contains(&needle) {
                let mtime = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                hits.push((rel_path(&directory, &entry.path()), mtime));
                if hits.len() >= limit * 4 {
                    break;
                }
            }
        }
        if hits.len() >= limit * 4 {
            break;
        }
    }
    hits.sort_by_key(|(_, mtime)| -mtime);
    let entries: Vec<Value> = hits
        .into_iter()
        .take(limit)
        .map(|(path, _)| json!({ "path": path, "type": "file" }))
        .collect();
    state.envelope(&query, json!(entries)).into_response()
}

pub async fn fs_write(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    let directory = state.location_ref(&query);
    let Some(rel) = query.get("path") else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "message": "path is required" }))).into_response();
    };
    let path = resolve(&directory, rel);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::write(&path, &body) {
        Ok(()) => state
            .envelope(
                &query,
                json!({ "path": path.to_string_lossy().replace('\\', "/"), "exists": true }),
            )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "message": err.to_string() }))).into_response(),
    }
}

pub async fn fs_watch() -> StatusCode {
    StatusCode::NO_CONTENT
}

// ---------- /api/vcs ----------

pub async fn git_cmd(dir: &str, args: &[&str]) -> Result<String, std::io::Error> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(args).current_dir(dir).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        #[allow(unused_imports)]
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.kill_on_drop(true).spawn()?.wait_with_output().await?;
    if !out.status.success() {
        return Err(std::io::Error::other("git failed"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

pub async fn git_file_statuses(dir: &str) -> Vec<Value> {
    let Ok(porcelain) = git_cmd(dir, &["status", "--porcelain=v1", "-uall"]).await else {
        return vec![];
    };
    let mut staged: HashMap<String, (i64, i64)> = HashMap::new();
    for (key, value) in numstat(dir, &["diff", "--numstat", "--cached"]).await {
        staged.insert(key, value);
    }
    for (key, value) in numstat(dir, &["diff", "--numstat"]).await {
        let e = staged.entry(key).or_insert((0, 0));
        e.0 += value.0;
        e.1 += value.1;
    }
    let mut out = Vec::new();
    for line in porcelain.lines() {
        let line = line.trim_end();
        if line.len() < 4 {
            continue;
        }
        let (x, y) = (&line[0..1], &line[1..2]);
        let file = line[3..].replace('\\', "/");
        let status = match (x, y) {
            ("?", "?") | ("A", _) => "added",
            ("D", _) | (_, "D") => "deleted",
            _ => "modified",
        };
        let (additions, deletions) = if x == "?" {
            let lines = std::fs::read_to_string(Path::new(dir).join(&file))
                .map(|c| c.lines().count() as i64)
                .unwrap_or(0);
            (lines, 0)
        } else {
            staged.get(&file).copied().unwrap_or((0, 0))
        };
        out.push(json!({ "file": file, "additions": additions, "deletions": deletions, "status": status }));
    }
    out
}

async fn numstat(dir: &str, args: &[&str]) -> HashMap<String, (i64, i64)> {
    let mut map = HashMap::new();
    if let Ok(text) = git_cmd(dir, args).await {
        for line in text.lines() {
            let mut it = line.splitn(3, '\t');
            let (Some(a), Some(d), Some(f)) = (it.next(), it.next(), it.next()) else { continue };
            map.insert(
                f.replace('\\', "/"),
                (a.parse().unwrap_or(0_i64), d.parse().unwrap_or(0_i64)),
            );
        }
    }
    map
}

pub async fn vcs_get(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let directory = state.location_ref(&query);
    let current = git_cmd(&directory, &["rev-parse", "--abbrev-ref", "HEAD"]).await.ok().map(|v| v.trim().to_string());
    let default = git_cmd(&directory, &["config", "--get", "init.defaultBranch"]).await.ok().map(|v| v.trim().to_string());
    let mut branch = serde_json::Map::new();
    if let Some(c) = current {
        branch.insert("current".into(), json!(c));
    }
    if let Some(d) = default {
        branch.insert("default".into(), json!(d));
    }
    state.envelope(&query, json!({ "provider": "git", "branch": Value::Object(branch) })).into_response()
}

pub async fn vcs_base(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    state.envelope(&query, Value::Null).into_response()
}

pub async fn vcs_status(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let directory = state.location_ref(&query);
    state.envelope(&query, json!(git_file_statuses(&directory).await)).into_response()
}

pub async fn vcs_branch_list(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let directory = state.location_ref(&query);
    let branches = git_cmd(&directory, &["branch", "--format=%(refname:short)"])
        .await
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>();
    state.envelope(&query, json!(branches)).into_response()
}

pub async fn vcs_diff(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let directory = state.location_ref(&query);
    state.envelope(&query, json!(git_diffs(&directory).await)).into_response()
}

/// FileDiff.Info entries from `git diff` sections plus untracked files.
pub async fn git_diffs(dir: &str) -> Vec<Value> {
    let statuses = git_file_statuses(dir).await;
    let Ok(diff) = git_cmd(dir, &["diff", "--no-color", "--binary=false"]).await else {
        return statuses
            .into_iter()
            .map(|s| json!({ "file": s["file"], "patch": "", "additions": s["additions"], "deletions": s["deletions"], "status": s["status"] }))
            .collect();
    };
    let mut sections: HashMap<String, String> = HashMap::new();
    let mut current: Option<(String, String)> = None;
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some((file, body)) = current.take() {
                sections.insert(file, body);
            }
            let path = rest
                .split(" b/")
                .nth(1)
                .unwrap_or(rest.split(" a/").nth(1).unwrap_or(""))
                .to_string();
            current = Some((path.replace('\\', "/"), String::new()));
        }
        if let Some((_, body)) = current.as_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }
    if let Some((file, body)) = current.take() {
        sections.insert(file, body);
    }
    statuses
        .into_iter()
        .map(|s| {
            let file = s["file"].as_str().unwrap_or("").to_string();
            let patch = if s["status"] == json!("added") && sections.get(&file).is_none() {
                std::fs::read_to_string(Path::new(dir).join(&file))
                    .map(|c| c.lines().map(|l| format!("+{l}")).collect::<Vec<_>>().join("\n"))
                    .unwrap_or_default()
            } else {
                sections.get(&file).cloned().unwrap_or_default()
            };
            json!({
                "file": file,
                "patch": patch,
                "additions": s["additions"],
                "deletions": s["deletions"],
                "status": s["status"],
            })
        })
        .collect()
}

pub async fn vcs_init() -> Response {
    (StatusCode::NOT_IMPLEMENTED, Json(json!({ "message": "vcs init is not supported" }))).into_response()
}

// ---------- /api/permission ----------

pub async fn permission_request_list(State(state): State<Arc<AppState>>, Query(query): Query<HashMap<String, String>>) -> Response {
    state.envelope(&query, json!([])).into_response()
}

pub async fn permission_saved_list() -> Json<Value> {
    Json(json!({ "data": [] }))
}

pub async fn permission_saved_update(AxPath(id): AxPath<String>) -> Response {
    let _ = id;
    StatusCode::NO_CONTENT.into_response()
}

pub async fn permission_saved_remove(AxPath(id): AxPath<String>) -> Response {
    let _ = id;
    StatusCode::NO_CONTENT.into_response()
}

pub async fn session_permission_list() -> Json<Value> {
    Json(json!({ "data": [] }))
}

pub async fn session_permission_create() -> Json<Value> {
    // Auto-allow: nothing ever waits on a request, so the list stays empty.
    Json(json!({ "data": null }))
}

pub async fn session_permission_get(AxPath((session_id, request_id)): AxPath<(String, String)>) -> Response {
    let _ = (session_id, request_id);
    (StatusCode::NOT_FOUND, Json(json!({ "message": "permission request not found" }))).into_response()
}

pub async fn session_permission_reply(AxPath((_session_id, _request_id)): AxPath<(String, String)>) -> StatusCode {
    StatusCode::NO_CONTENT
}

// ---------- /api/mcp ----------

pub async fn mcp_list(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    state.envelope(&query, json!([])).into_response()
}

pub async fn mcp_resource() -> Response {
    // /api/mcp/resource and /api/mcp/resource/{server} share this handler shape via two routes.
    (StatusCode::OK, Json(json!([]))).into_response()
}

pub async fn mcp_mutation() -> Response {
    (StatusCode::NOT_IMPLEMENTED, Json(json!({ "message": "mcp management is not supported" }))).into_response()
}

// ---------- /api/pty + /api/shell ----------

pub async fn pty_list(State(state): State<Arc<AppState>>, Query(query): Query<HashMap<String, String>>) -> Response {
    state.envelope(&query, json!([])).into_response()
}

pub async fn pty_create() -> Response {
    (StatusCode::NOT_IMPLEMENTED, Json(json!({ "message": "persistent pty is not enabled in this build" }))).into_response()
}

pub async fn pty_get(AxPath(id): AxPath<String>) -> Response {
    let _ = id;
    (StatusCode::NOT_FOUND, Json(json!({ "message": "pty not found" }))).into_response()
}

pub async fn pty_update(AxPath(id): AxPath<String>) -> Response {
    let _ = id;
    (StatusCode::NOT_FOUND, Json(json!({ "message": "pty not found" }))).into_response()
}

pub async fn pty_remove(AxPath(id): AxPath<String>) -> Response {
    let _ = id;
    StatusCode::NO_CONTENT.into_response()
}

pub async fn pty_token(AxPath(id): AxPath<String>) -> Response {
    let _ = id;
    (StatusCode::NOT_FOUND, Json(json!({ "message": "pty not found" }))).into_response()
}

pub async fn shell_list(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    state.envelope(&query, json!([])).into_response()
}

pub async fn shell_create() -> Response {
    pty_create().await
}

pub async fn command_list(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    state.envelope(&query, json!([])).into_response()
}

// ---------- misc ----------

pub async fn ok_empty() -> Json<Value> {
    Json(json!({ "data": [] }))
}

pub async fn ok_null() -> Json<Value> {
    Json(json!({ "data": Value::Null }))
}

pub fn now() -> i64 {
    now_ms() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_normalizes_traversal() {
        let p = resolve("C:/work", "../secret.txt");
        assert_eq!(p.to_string_lossy().replace('\\', "/"), "C:/secret.txt");
        let p = resolve("C:/work", "src//main.rs");
        assert_eq!(p.to_string_lossy().replace('\\', "/"), "C:/work/src/main.rs");
    }

    #[test]
    fn rel_path_strips_root() {
        assert_eq!(rel_path("C:/work", Path::new("C:/work/src/a.rs")), "src/a.rs");
        assert_eq!(rel_path("C:/work", Path::new("D:/other/a.rs")), "D:/other/a.rs");
    }

    #[test]
    fn httpdate_epoch() {
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let v = httpdate_format(t).unwrap();
        assert_eq!(v.to_str().unwrap(), "Tue, 14 Nov 2023 22:13:20 GMT");
    }
}
