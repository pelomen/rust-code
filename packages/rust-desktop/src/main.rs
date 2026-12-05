#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod proxy;
mod rpc;
mod sidecar;
mod storage;

use crate::rpc::{handle_rpc, AppEvent, SharedState};
use crate::storage::AppStorage;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, RwLock};
use tao::dpi::{LogicalPosition, LogicalSize};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Fullscreen, Icon, WindowBuilder};
use wry::WebViewBuilder;

#[cfg(windows)]
use tao::platform::windows::WindowExtWindows;
#[cfg(windows)]
use wry::WebViewBuilderExtWindows;

static ICON_PNG: &[u8] = include_bytes!("../icons/icon.png");
static BRIDGE_JS: &str = include_str!("bridge.js");

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn load_window_icon() -> Option<Icon> {
    let decoder = png::Decoder::new(std::io::Cursor::new(ICON_PNG));
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let rgba = buf[..info.buffer_size()].to_vec();
    Icon::from_rgba(rgba, info.width, info.height).ok()
}

fn build_init_script(storage: &AppStorage, window_id: &str) -> String {
    let names = vec![
        "opencode.global.dat".to_string(),
        "default.dat".to_string(),
        format!("opencode.window.{window_id}.dat"),
    ];
    let snapshot = storage.storage_snapshot(&names);
    let settings = storage.settings();
    let cfg = json!({
        "windowID": window_id,
        "bootstrap": {
            "id": window_id,
            "kind": "main",
            "firstLaunchPending": !settings.first_launch_complete,
            "packaged": true,
        },
        "storageSnapshot": snapshot,
        "plugins": [],
    });
    let cfg_json = serde_json::to_string(&cfg).unwrap_or_else(|_| "{}".to_string());
    BRIDGE_JS.replace("__RUST_BOOTSTRAP_CONFIG__", &cfg_json)
}

#[cfg(windows)]
fn apply_dwm_dark_mode(hwnd: isize, dark: bool) {
    use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
    let val: i32 = if dark { 1 } else { 0 };
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd as _,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            &val as *const i32 as *const _,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

#[cfg(windows)]
fn flash_window(hwnd: isize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{FlashWindowEx, FLASHWINFO, FLASHW_TRAY, FLASHW_TIMERNOFG};
    let info = FLASHWINFO {
        cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
        hwnd: hwnd as _,
        dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
        uCount: 3,
        dwTimeout: 0,
    };
    unsafe {
        let _ = FlashWindowEx(&info);
    }
}

fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .expect("Failed to start Tokio runtime");

    let storage = AppStorage::open();
    let saved = storage.settings();
    let sidecar = Arc::new(RwLock::new(None));

    let (ui_port, proxy_port) = rt.block_on(async {
        let ui = proxy::start_static_server()
            .await
            .expect("Failed to start UI server");
        let px = proxy::start_sidecar_proxy(Arc::clone(&sidecar))
            .await
            .expect("Failed to start sidecar proxy");
        (ui, px)
    });

    // Warm up sidecar discovery/start immediately in background while WebView2 boots
    let sidecar_warmup = Arc::clone(&sidecar);
    rt.spawn(async move {
        if let Ok(ep) = sidecar::ensure_sidecar().await {
            *sidecar_warmup.write().unwrap() = Some(ep);
        }
    });

    let event_loop = EventLoopBuilder::<AppEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let window_id = "main".to_string();
    let init_script = build_init_script(&storage, &window_id);

    let state = Arc::new(SharedState {
        storage,
        sidecar,
        proxy_port,
        ui_port,
        picked_tokens: Mutex::new(std::collections::HashMap::new()),
        zoom_factor: Mutex::new(saved.zoom_level),
        fullscreen: Mutex::new(false),
        focused: Mutex::new(true),
        events_request_id: Mutex::new(None),
        proxy: proxy.clone(),
    });

    let mut wb = WindowBuilder::new()
        .with_title("Rust Code")
        .with_inner_size(LogicalSize::new(saved.window_width, saved.window_height))
        .with_min_inner_size(LogicalSize::new(640, 480))
        .with_decorations(false)
        .with_resizable(true)
        .with_visible(false);

    if let (Some(x), Some(y)) = (saved.window_x, saved.window_y) {
        wb = wb.with_position(LogicalPosition::new(x, y));
    }
    if let Some(icon) = load_window_icon() {
        wb = wb.with_window_icon(Some(icon));
    }

    let window = wb.build(&event_loop).expect("Failed to create window");
    if saved.window_maximized {
        window.set_maximized(true);
    }

    #[cfg(windows)]
    {
        apply_dwm_dark_mode(window.hwnd() as isize, true);
    }

    let bg = parse_hex_color(&saved.background_color).unwrap_or((19, 16, 16, 255));

    let ipc_state = Arc::clone(&state);
    let rt_handle = rt.handle().clone();
    let win_proxy = proxy.clone();

    let mut webview_builder = WebViewBuilder::new()
        .with_url(format!("http://127.0.0.1:{ui_port}/"))
        .with_initialization_script(&init_script)
        .with_background_color(bg)
        .with_devtools(cfg!(debug_assertions))
        .with_ipc_handler(move |req| {
            let body = req.body();
            let Ok(val) = serde_json::from_str::<Value>(body) else {
                return;
            };
            match val.get("kind").and_then(|k| k.as_str()) {
                Some("win") => {
                    if let Some(action) = val.get("action").and_then(|a| a.as_str()) {
                        let _ = win_proxy.send_event(AppEvent::WindowAction(action.to_string()));
                    }
                }
                Some("rpc") => {
                    if let Some(msg) = val.get("message").cloned() {
                        let st = Arc::clone(&ipc_state);
                        rt_handle.spawn(async move {
                            handle_rpc(st, msg).await;
                        });
                    }
                }
                _ => {}
            }
        });

    #[cfg(windows)]
    {
        webview_builder = webview_builder
            .with_browser_extensions_enabled(false)
            .with_additional_browser_args("--disable-backgrounding-occluded-windows=false");
    }

    let webview = webview_builder.build(&window).expect("Failed to create WebView2");
    if (saved.zoom_level - 1.0).abs() > 0.001 {
        let _ = webview.zoom(saved.zoom_level);
    }
    window.set_visible(true);

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::WindowEvent { event: win_event, .. } => match win_event {
                WindowEvent::CloseRequested => {
                    save_window_geometry(&window, &state);
                    *control_flow = ControlFlow::Exit;
                }
                WindowEvent::Focused(f) => {
                    *state.focused.lock().unwrap() = f;
                    state.emit_desktop_event(json!({ "_tag": "WindowFocusChanged", "focused": f }));
                }
                WindowEvent::Resized(_) | WindowEvent::Moved(_) => {
                    // Keep lightweight geometry updated on close
                }
                _ => {}
            },
            Event::UserEvent(app_event) => match app_event {
                AppEvent::SendToRenderer(json_str) => {
                    let script = format!("window.__rustIpcRecv && window.__rustIpcRecv({json_str});");
                    let _ = webview.evaluate_script(&script);
                }
                AppEvent::WindowAction(action) => match action.as_str() {
                    "drag" => {
                        let _ = window.drag_window();
                    }
                    "minimize" => window.set_minimized(true),
                    "toggleMaximize" => window.set_maximized(!window.is_maximized()),
                    "toggleFullscreen" => {
                        let next = window.fullscreen().is_none();
                        window.set_fullscreen(if next { Some(Fullscreen::Borderless(None)) } else { None });
                        *state.fullscreen.lock().unwrap() = next;
                        state.emit_desktop_event(json!({ "_tag": "WindowFullscreenChanged", "fullscreen": next }));
                    }
                    "close" => {
                        save_window_geometry(&window, &state);
                        *control_flow = ControlFlow::Exit;
                    }
                    "show" => window.set_visible(true),
                    "focus" => window.set_focus(),
                    _ => {}
                },
                AppEvent::SetZoom(factor) => {
                    let _ = webview.zoom(factor);
                }
                AppEvent::SetTitlebarDark(dark) => {
                    #[cfg(windows)]
                    apply_dwm_dark_mode(window.hwnd() as isize, dark);
                    let _ = dark;
                }
                AppEvent::RequestAttention => {
                    #[cfg(windows)]
                    flash_window(window.hwnd() as isize);
                }
                AppEvent::Reload => {
                    let _ = webview.evaluate_script("location.reload();");
                }
                AppEvent::ToggleDevTools => {
                    #[cfg(debug_assertions)]
                    {
                        if webview.is_devtools_open() {
                            webview.close_devtools();
                        } else {
                            webview.open_devtools();
                        }
                    }
                }
                AppEvent::Relaunch => {
                    save_window_geometry(&window, &state);
                    if let Ok(exe) = std::env::current_exe() {
                        let _ = std::process::Command::new(exe).spawn();
                    }
                    *control_flow = ControlFlow::Exit;
                }
            },
            _ => {}
        }
    });
}

fn save_window_geometry(window: &tao::window::Window, state: &SharedState) {
    let maximized = window.is_maximized();
    let scale = window.scale_factor();
    let size = window.inner_size().to_logical::<u32>(scale);
    let pos = window.outer_position().ok().map(|p| p.to_logical::<i32>(scale));
    state.storage.update_settings(|s| {
        s.window_maximized = maximized;
        if !maximized && size.width >= 640 && size.height >= 480 {
            s.window_width = size.width;
            s.window_height = size.height;
        }
        if !maximized {
            if let Some(p) = pos {
                s.window_x = Some(p.x);
                s.window_y = Some(p.y);
            }
        }
    });
}

fn parse_hex_color(hex: &str) -> Option<(u8, u8, u8, u8)> {
    let h = hex.trim().strip_prefix('#')?;
    if h.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&h[0..2], 16).ok()?;
    let g = u8::from_str_radix(&h[2..4], 16).ok()?;
    let b = u8::from_str_radix(&h[4..6], 16).ok()?;
    Some((r, g, b, 255))
}
