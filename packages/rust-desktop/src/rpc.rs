use crate::sidecar::{ensure_sidecar, SidecarEndpoint};
use crate::storage::AppStorage;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use tao::event_loop::EventLoopProxy;

#[derive(Debug, Clone)]
pub enum AppEvent {
    SendToRenderer(String),
    WindowAction(String),
    SetZoom(f64),
    SetTitlebarDark(bool),
    RequestAttention,
    Reload,
    ToggleDevTools,
    Relaunch,
}

pub struct SharedState {
    pub storage: AppStorage,
    pub sidecar: Arc<RwLock<Option<SidecarEndpoint>>>,
    pub proxy_port: u16,
    pub ui_port: u16,
    pub picked_tokens: Mutex<HashMap<String, Vec<PathBuf>>>,
    pub zoom_factor: Mutex<f64>,
    pub fullscreen: Mutex<bool>,
    pub focused: Mutex<bool>,
    pub events_request_id: Mutex<Option<Value>>,
    pub proxy: EventLoopProxy<AppEvent>,
}

impl SharedState {
    pub fn emit_desktop_event(&self, event: Value) {
        let req_id = self.events_request_id.lock().unwrap().clone();
        if let Some(request_id) = req_id {
            let msg = json!({
                "_tag": "Chunk",
                "requestId": request_id,
                "values": [event],
            });
            self.send_rpc_reply(msg);
        }
    }

    pub fn send_rpc_reply(&self, msg: Value) {
        if let Ok(serialized) = serde_json::to_string(&msg) {
            let _ = self.proxy.send_event(AppEvent::SendToRenderer(serialized));
        }
    }
}

fn reply_ok(state: &SharedState, id: Value, value: Value) {
    state.send_rpc_reply(json!({
        "_tag": "Exit",
        "requestId": id,
        "exit": {
            "_tag": "Success",
            "value": value,
        }
    }));
}

fn reply_err(state: &SharedState, id: Value, message: impl Into<String>) {
    state.send_rpc_reply(json!({
        "_tag": "Exit",
        "requestId": id,
        "exit": {
            "_tag": "Failure",
            "cause": [{ "_tag": "Fail", "error": message.into() }]
        }
    }));
}

pub async fn handle_rpc(state: Arc<SharedState>, msg: Value) {
    let tag_kind = msg.get("_tag").and_then(|v| v.as_str()).unwrap_or("");
    if tag_kind != "Request" {
        return;
    }

    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    let tag = msg.get("tag").and_then(|v| v.as_str()).unwrap_or("");
    let payload = msg.get("payload").cloned().unwrap_or(Value::Null);

    match tag {
        "DesktopEvents" => {
            *state.events_request_id.lock().unwrap() = Some(id);
        }
        "AppAwaitInitialization" | "AppReconnectService" => {
            match ensure_sidecar().await {
                Ok(ep) => {
                    *state.sidecar.write().unwrap() = Some(ep);
                    reply_ok(&state, id, json!({ "url": format!("http://127.0.0.1:{}", state.proxy_port) }));
                }
                Err(err) => {
                    reply_err(&state, id, err);
                }
            }
        }
        "AppTakeDeepLinks" => reply_ok(&state, id, json!([])),
        "AppIsFirstLaunchOnboardingPending" => {
            let pending = !state.storage.settings().first_launch_complete;
            reply_ok(&state, id, json!(pending));
        }
        "AppFinishFirstLaunchOnboarding" => {
            let create = payload
                .get("createDefaultProject")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut dir_out: Option<String> = None;
            if create {
                let docs = std::env::var_os("USERPROFILE")
                    .map(|p| PathBuf::from(p).join("Documents").join("Rust Code"))
                    .unwrap_or_else(|| state.storage.data_dir().join("workspace"));
                if std::fs::create_dir_all(&docs).is_ok() {
                    dir_out = Some(docs.to_string_lossy().to_string());
                }
            }
            state.storage.update_settings(|s| s.first_launch_complete = true);
            reply_ok(&state, id, json!(dir_out));
        }
        "AppCheckAppExists" => {
            let app = payload.get("appName").and_then(|v| v.as_str()).unwrap_or("");
            reply_ok(&state, id, json!(resolve_app_exe(app).is_some()));
        }
        "AppResolveAppPath" => {
            let app = payload.get("appName").and_then(|v| v.as_str()).unwrap_or("");
            reply_ok(&state, id, json!(resolve_app_exe(app)));
        }
        "AppSetBackgroundColor" => {
            if let Some(color) = payload.get("color").and_then(|v| v.as_str()) {
                state.storage.update_settings(|s| s.background_color = color.to_string());
            }
            reply_ok(&state, id, Value::Null);
        }
        "AppExportDebugLogs" => {
            let downloads = std::env::var_os("USERPROFILE")
                .map(|p| PathBuf::from(p).join("Downloads"))
                .unwrap_or_else(|| state.storage.data_dir().to_path_buf());
            let out = downloads.join("rust-code-debug.json");
            let summary = json!({
                "app": "Rust Code",
                "version": env!("CARGO_PKG_VERSION"),
                "proxyPort": state.proxy_port,
                "uiPort": state.ui_port,
                "sidecar": state.sidecar.read().unwrap().as_ref().map(|e| &e.url),
                "settings": state.storage.settings(),
            });
            let _ = std::fs::write(&out, serde_json::to_string_pretty(&summary).unwrap_or_default());
            reply_ok(&state, id, json!(out.to_string_lossy().to_string()));
        }
        "AppSetForceFocus" | "AppRecordFatalRendererError" | "AppSetNativeTranslations" => {
            reply_ok(&state, id, Value::Null);
        }
        "AppGetSpellcheckEnabled" => reply_ok(&state, id, json!(state.storage.settings().spellcheck)),
        "AppSetSpellcheckEnabled" => {
            if let Some(enabled) = payload.get("enabled").and_then(|v| v.as_bool()) {
                state.storage.update_settings(|s| s.spellcheck = enabled);
            }
            reply_ok(&state, id, Value::Null);
        }
        "AppGetSmoothScrollingEnabled" => {
            reply_ok(&state, id, json!(state.storage.settings().smooth_scrolling))
        }
        "AppSetSmoothScrollingEnabled" => {
            if let Some(enabled) = payload.get("enabled").and_then(|v| v.as_bool()) {
                state.storage.update_settings(|s| s.smooth_scrolling = enabled);
            }
            reply_ok(&state, id, Value::Null);
        }
        "AppGetKeepServiceRunning" => {
            reply_ok(&state, id, json!(state.storage.settings().keep_service_running))
        }
        "AppSetKeepServiceRunning" => {
            if let Some(enabled) = payload.get("enabled").and_then(|v| v.as_bool()) {
                state.storage.update_settings(|s| s.keep_service_running = enabled);
            }
            reply_ok(&state, id, Value::Null);
        }
        "AppRelaunch" => {
            let _ = state.proxy.send_event(AppEvent::Relaunch);
            reply_ok(&state, id, Value::Null);
        }

        // Storage & Drafts
        "StorageItems" => {
            let name = payload.get("name").and_then(|v| v.as_str()).unwrap_or("default.dat");
            let ns = state.storage.store_items(name);
            reply_ok(&state, id, json!({ "items": ns.items, "revision": ns.revision }));
        }
        "StorageUpdate" => {
            let name = payload.get("name").and_then(|v| v.as_str()).unwrap_or("default.dat");
            let insert: HashMap<String, String> = payload
                .get("insert")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let remove: Vec<String> = payload
                .get("remove")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let rev = state.storage.store_update(name, insert, remove);
            reply_ok(&state, id, json!(rev));
        }
        "StorageClear" => {
            let name = payload.get("name").and_then(|v| v.as_str()).unwrap_or("default.dat");
            state.storage.store_clear(name);
            reply_ok(&state, id, Value::Null);
        }
        "DraftsGet" => {
            let key = payload.get("key").and_then(|v| v.as_str()).unwrap_or("");
            reply_ok(&state, id, json!(state.storage.draft_get(key)));
        }
        "DraftsSet" => {
            let key = payload.get("key").and_then(|v| v.as_str()).unwrap_or("");
            let value = payload.get("value").and_then(|v| v.as_str()).unwrap_or("");
            let strict = payload.get("strict").and_then(|v| v.as_bool()).unwrap_or(false);
            let missing = state.storage.draft_set(key, value, strict);
            reply_ok(&state, id, json!(missing));
        }
        "DraftsDelete" => {
            let key = payload.get("key").and_then(|v| v.as_str()).unwrap_or("");
            state.storage.draft_delete(key);
            reply_ok(&state, id, Value::Null);
        }
        "DraftsPutBlob" => {
            let bytes = payload
                .get("data")
                .and_then(|v| v.get("__rust_b64"))
                .and_then(|v| v.as_str())
                .and_then(|b64| B64.decode(b64).ok())
                .unwrap_or_default();
            let blob_id = state.storage.draft_put_blob(&bytes);
            reply_ok(&state, id, json!(blob_id));
        }
        "DraftsGetBlob" => {
            let blob_id = payload.get("id").and_then(|v| v.as_str()).unwrap_or("");
            match state.storage.draft_get_blob(blob_id) {
                Some(bytes) => reply_ok(&state, id, json!({ "__rust_b64": B64.encode(bytes) })),
                None => reply_ok(&state, id, Value::Null),
            }
        }

        // Files & Native Dialogs & Clipboard
        "FilesOpenDirectoryPicker" => {
            let opts = payload.get("options");
            let multiple = opts.and_then(|o| o.get("multiple")).and_then(|v| v.as_bool()).unwrap_or(false);
            let title = opts.and_then(|o| o.get("title")).and_then(|v| v.as_str()).map(|s| s.to_string());
            let default_path = opts.and_then(|o| o.get("defaultPath")).and_then(|v| v.as_str()).map(PathBuf::from);
            let res = tokio::task::spawn_blocking(move || {
                let mut dialog = rfd::FileDialog::new();
                if let Some(t) = title {
                    dialog = dialog.set_title(t);
                }
                if let Some(p) = default_path {
                    dialog = dialog.set_directory(p);
                }
                if multiple {
                    dialog
                        .pick_folders()
                        .map(|list| json!(list.into_iter().map(|p| p.to_string_lossy().to_string()).collect::<Vec<_>>()))
                        .unwrap_or(Value::Null)
                } else {
                    dialog
                        .pick_folder()
                        .map(|p| json!(p.to_string_lossy().to_string()))
                        .unwrap_or(Value::Null)
                }
            })
            .await
            .unwrap_or(Value::Null);
            reply_ok(&state, id, res);
        }
        "FilesOpenFilePicker" => {
            let opts = payload.get("options");
            let multiple = opts.and_then(|o| o.get("multiple")).and_then(|v| v.as_bool()).unwrap_or(false);
            let title = opts.and_then(|o| o.get("title")).and_then(|v| v.as_str()).map(|s| s.to_string());
            let default_path = opts.and_then(|o| o.get("defaultPath")).and_then(|v| v.as_str()).map(PathBuf::from);
            let extensions: Vec<String> = opts
                .and_then(|o| o.get("extensions"))
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
                .unwrap_or_default();

            let picked = tokio::task::spawn_blocking(move || {
                let mut dialog = rfd::FileDialog::new();
                if let Some(t) = title {
                    dialog = dialog.set_title(t);
                }
                if let Some(p) = default_path {
                    dialog = dialog.set_directory(p);
                }
                if !extensions.is_empty() {
                    let refs: Vec<&str> = extensions.iter().map(|s| s.as_str()).collect();
                    dialog = dialog.add_filter("Files", &refs);
                }
                if multiple {
                    dialog.pick_files()
                } else {
                    dialog.pick_file().map(|f| vec![f])
                }
            })
            .await
            .unwrap_or(None);

            match picked {
                Some(paths) if !paths.is_empty() => {
                    let token = format!("pick-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
                    let files: Vec<Value> = paths
                        .iter()
                        .map(|p| {
                            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("file").to_string();
                            let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                            json!({
                                "path": p.to_string_lossy().to_string(),
                                "name": name,
                                "size": size,
                            })
                        })
                        .collect();
                    state.picked_tokens.lock().unwrap().insert(token.clone(), paths);
                    reply_ok(&state, id, json!({ "token": token, "files": files }));
                }
                _ => reply_ok(&state, id, Value::Null),
            }
        }
        "FilesReadPickedFile" => {
            let token = payload.get("token").and_then(|v| v.as_str()).unwrap_or("");
            let req_path = payload.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let allowed = state
                .picked_tokens
                .lock()
                .unwrap()
                .get(token)
                .map(|list| list.iter().any(|p| p.to_string_lossy() == req_path))
                .unwrap_or(false);
            if !allowed {
                reply_err(&state, id, "File not authorized by picker token");
                return;
            }
            match std::fs::read(req_path) {
                Ok(bytes) => reply_ok(&state, id, json!({ "__rust_b64": B64.encode(bytes) })),
                Err(e) => reply_err(&state, id, e.to_string()),
            }
        }
        "FilesReleasePickedFiles" => {
            let token = payload.get("token").and_then(|v| v.as_str()).unwrap_or("");
            state.picked_tokens.lock().unwrap().remove(token);
            reply_ok(&state, id, Value::Null);
        }
        "FilesSaveFile" => {
            let content = payload.get("content").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let title = payload.get("options").and_then(|o| o.get("title")).and_then(|v| v.as_str()).map(|s| s.to_string());
            let default_path = payload.get("options").and_then(|o| o.get("defaultPath")).and_then(|v| v.as_str()).map(|s| s.to_string());
            let saved = tokio::task::spawn_blocking(move || {
                let mut dialog = rfd::FileDialog::new();
                if let Some(t) = title {
                    dialog = dialog.set_title(t);
                }
                if let Some(p) = default_path {
                    let pb = PathBuf::from(&p);
                    if let Some(dir) = pb.parent() {
                        if !dir.as_os_str().is_empty() {
                            dialog = dialog.set_directory(dir);
                        }
                    }
                    if let Some(name) = pb.file_name().and_then(|n| n.to_str()) {
                        dialog = dialog.set_file_name(name);
                    }
                }
                if let Some(target) = dialog.save_file() {
                    std::fs::write(target, content).is_ok()
                } else {
                    false
                }
            })
            .await
            .unwrap_or(false);
            reply_ok(&state, id, json!(saved));
        }
        "FilesOpenExternal" => {
            if let Some(url) = payload.get("url").and_then(|v| v.as_str()) {
                if url.starts_with("http://") || url.starts_with("https://") || url.starts_with("mailto:") {
                    let _ = open::that_detached(url);
                }
            }
            reply_ok(&state, id, Value::Null);
        }
        "FilesOpenBrowser" => {
            let ok = payload
                .get("url")
                .and_then(|v| v.as_str())
                .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
                .map(|u| open::that_detached(u).is_ok())
                .unwrap_or(false);
            reply_ok(&state, id, json!(ok));
        }
        "FilesOpenPath" => {
            let target = payload.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let app = payload.get("application").and_then(|v| v.as_str());
            let res = match app {
                Some(exe) if !exe.is_empty() => open::with_detached(target, exe),
                _ => open::that_detached(target),
            };
            match res {
                Ok(_) => reply_ok(&state, id, Value::Null),
                Err(e) => reply_ok(&state, id, json!(e.to_string())),
            }
        }
        "FilesRevealPath" => {
            let target = payload.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let exists = std::path::Path::new(target).exists();
            if exists {
                #[cfg(windows)]
                {
                    let _ = std::process::Command::new("explorer.exe")
                        .arg(format!("/select,{target}"))
                        .spawn();
                }
                #[cfg(not(windows))]
                {
                    let _ = open::that_detached(target);
                }
            }
            reply_ok(&state, id, json!(exists));
        }
        "FilesStartDrag" => reply_ok(&state, id, json!(false)),
        "FilesReadClipboardImage" => {
            let img_json = tokio::task::spawn_blocking(read_clipboard_png)
                .await
                .unwrap_or(Value::Null);
            reply_ok(&state, id, img_json);
        }
        "FilesWriteClipboardText" => {
            let text = payload.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(mut cb) = arboard::Clipboard::new() {
                    let _ = cb.set_text(text);
                }
            })
            .await;
            reply_ok(&state, id, Value::Null);
        }

        // Window & Chrome
        "WindowThemeReady" => {
            let _ = state.proxy.send_event(AppEvent::WindowAction("show".into()));
            reply_ok(&state, id, Value::Null);
        }
        "WindowGetFocused" => reply_ok(&state, id, json!(*state.focused.lock().unwrap())),
        "WindowGetFullscreen" => reply_ok(&state, id, json!(*state.fullscreen.lock().unwrap())),
        "WindowSetFocus" => {
            let _ = state.proxy.send_event(AppEvent::WindowAction("focus".into()));
            reply_ok(&state, id, Value::Null);
        }
        "WindowShow" => {
            let _ = state.proxy.send_event(AppEvent::WindowAction("show".into()));
            reply_ok(&state, id, Value::Null);
        }
        "WindowRequestAttention" => {
            let _ = state.proxy.send_event(AppEvent::RequestAttention);
            reply_ok(&state, id, Value::Null);
        }
        "WindowOpenSettings" => {
            let url = payload.get("url").and_then(|v| v.as_str()).unwrap_or("/settings");
            state.emit_desktop_event(json!({ "_tag": "WindowNavigate", "url": url }));
            reply_ok(&state, id, json!(true));
        }
        "WindowGetZoomFactor" => reply_ok(&state, id, json!(*state.zoom_factor.lock().unwrap())),
        "WindowSetZoomFactor" => {
            if let Some(factor) = payload.get("factor").and_then(|v| v.as_f64()) {
                *state.zoom_factor.lock().unwrap() = factor;
                let _ = state.proxy.send_event(AppEvent::SetZoom(factor));
            }
            reply_ok(&state, id, Value::Null);
        }
        "WindowGetZoomLevel" => reply_ok(&state, id, json!(state.storage.settings().zoom_level)),
        "WindowSetZoomLevel" => {
            if let Some(level) = payload.get("level").and_then(|v| v.as_f64()) {
                state.storage.update_settings(|s| s.zoom_level = level);
                *state.zoom_factor.lock().unwrap() = level;
                let _ = state.proxy.send_event(AppEvent::SetZoom(level));
                state.emit_desktop_event(json!({
                    "_tag": "WindowZoomChanged",
                    "factor": level,
                    "level": level,
                }));
            }
            reply_ok(&state, id, Value::Null);
        }
        "WindowGetPinchZoomEnabled" => reply_ok(&state, id, json!(state.storage.settings().pinch_zoom)),
        "WindowSetPinchZoomEnabled" => {
            if let Some(enabled) = payload.get("enabled").and_then(|v| v.as_bool()) {
                state.storage.update_settings(|s| s.pinch_zoom = enabled);
                state.emit_desktop_event(json!({ "_tag": "WindowPinchZoomChanged", "enabled": enabled }));
            }
            reply_ok(&state, id, Value::Null);
        }
        "WindowSetTitlebar" => {
            let mode = payload
                .get("theme")
                .and_then(|t| t.get("mode"))
                .and_then(|m| m.as_str())
                .unwrap_or("dark");
            let _ = state.proxy.send_event(AppEvent::SetTitlebarDark(mode == "dark"));
            reply_ok(&state, id, Value::Null);
        }
        "WindowRequestMicrophone" => reply_ok(&state, id, json!(true)),
        "WindowSetVoiceCallActive"
        | "WindowSetTrafficLightsPosition"
        | "WindowSetTaskbarBadge"
        | "WindowSetTaskbarProgress"
        | "WindowShowToast"
        | "WindowDismissToast" => reply_ok(&state, id, Value::Null),

        // Menu
        "MenuRunAction" => {
            let action = payload.get("action").and_then(|v| v.as_str()).unwrap_or("");
            match action {
                "window.minimize" => {
                    let _ = state.proxy.send_event(AppEvent::WindowAction("minimize".into()));
                }
                "window.toggleMaximize" => {
                    let _ = state.proxy.send_event(AppEvent::WindowAction("toggleMaximize".into()));
                }
                "window.close" => {
                    let _ = state.proxy.send_event(AppEvent::WindowAction("close".into()));
                }
                "view.toggleFullscreen" => {
                    let _ = state.proxy.send_event(AppEvent::WindowAction("toggleFullscreen".into()));
                }
                "view.reload" => {
                    let _ = state.proxy.send_event(AppEvent::Reload);
                }
                "view.toggleDevTools" => {
                    let _ = state.proxy.send_event(AppEvent::ToggleDevTools);
                }
                "app.relaunch" => {
                    let _ = state.proxy.send_event(AppEvent::Relaunch);
                }
                _ => {}
            }
            reply_ok(&state, id, Value::Null);
        }

        // Plugins
        "PluginMenubarItems" => reply_ok(&state, id, json!([])),
        "PluginGuis" => reply_ok(&state, id, json!({ "plugins": [], "reserved": [] })),
        "PluginList" => reply_ok(&state, id, json!([])),
        "PluginSubscribe" => reply_ok(&state, id, json!({ "available": false })),
        "PluginConfigure" | "PluginEmbed" | "PluginMenubarItem" | "PluginCapture" => {
            reply_ok(&state, id, Value::Null)
        }
        "PluginCall" | "PluginEnable" | "PluginDisable" | "PluginReload" => {
            reply_err(&state, id, "unavailable")
        }

        _ => reply_ok(&state, id, Value::Null),
    }
}

fn read_clipboard_png() -> Value {
    let Ok(mut cb) = arboard::Clipboard::new() else {
        return Value::Null;
    };
    let Ok(img) = cb.get_image() else {
        return Value::Null;
    };
    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, img.width as u32, img.height as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let Ok(mut writer) = encoder.write_header() else {
            return Value::Null;
        };
        if writer.write_image_data(&img.bytes).is_err() {
            return Value::Null;
        }
    }
    json!({
        "buffer": { "__rust_b64": B64.encode(png_bytes) },
        "width": img.width,
        "height": img.height,
    })
}

fn resolve_app_exe(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let candidates: &[&str] = match lower.as_str() {
        "vscode" | "visual studio code" | "code" => &["code.cmd", "code.exe"],
        "cursor" => &["cursor.cmd", "cursor.exe"],
        "zed" => &["zed.exe"],
        "powershell" => &["pwsh.exe", "powershell.exe"],
        "windows-terminal" | "windows terminal" => &["wt.exe"],
        "file-explorer" | "explorer" => &["explorer.exe"],
        _ => &[],
    };
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            for bin in candidates {
                let full = dir.join(bin);
                if full.exists() {
                    return Some(full.to_string_lossy().to_string());
                }
            }
        }
    }
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let local = PathBuf::from(local);
        let extra = match lower.as_str() {
            "vscode" | "visual studio code" | "code" => {
                vec![local.join("Programs").join("Microsoft VS Code").join("Code.exe")]
            }
            "cursor" => vec![local.join("Programs").join("cursor").join("Cursor.exe")],
            "zed" => vec![local.join("Programs").join("Zed").join("Zed.exe")],
            _ => vec![],
        };
        for p in extra {
            if p.exists() {
                return Some(p.to_string_lossy().to_string());
            }
        }
    }
    None
}
