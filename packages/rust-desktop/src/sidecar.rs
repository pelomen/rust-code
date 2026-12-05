use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::Deserialize;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Debug, Clone)]
pub struct SidecarEndpoint {
    pub url: String,
    pub host_port: String,
    pub auth_header: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ServiceRegistration {
    url: String,
    pid: Option<u32>,
    password: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiInfo {
    pid: Option<u32>,
}

pub fn service_registration_path() -> PathBuf {
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            home.join(".local").join("state")
        });
    state_home.join("opencode").join("service.json")
}

pub fn resolve_cli_binary() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("OPENCODE_CLI_BIN").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(p);
        if path.exists() {
            return Some(path);
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in ["opencode-cli.exe", "opencode.exe", "opencode-cli", "opencode"] {
                let candidate = dir.join(name);
                if candidate.exists() {
                    return Some(candidate);
                }
            }
        }
    }

    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let local = PathBuf::from(local);
            let candidates = [
                local.join("Programs").join("ai.opencode.desktop").join("resources").join("opencode-cli.exe"),
                local.join("Programs").join("ai.opencode.desktop.beta").join("resources").join("opencode-cli.exe"),
                local.join("opencode").join("opencode.exe"),
            ];
            for c in candidates {
                if c.exists() {
                    return Some(c);
                }
            }
        }
        if let Some(home) = std::env::var_os("USERPROFILE") {
            let c = PathBuf::from(home).join(".opencode").join("bin").join("opencode.exe");
            if c.exists() {
                return Some(c);
            }
        }
    }

    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            for name in ["opencode-cli.exe", "opencode.exe", "opencode-cli", "opencode"] {
                let c = dir.join(name);
                if c.exists() {
                    return Some(c);
                }
            }
        }
    }

    None
}

async fn probe_service(reg: &ServiceRegistration) -> Option<SidecarEndpoint> {
    let mut url = reg.url.trim_end_matches('/').to_string();
    if url.contains("://0.0.0.0:") {
        url = url.replace("://0.0.0.0:", "://127.0.0.1:");
    }
    let host_port = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?
        .split('/')
        .next()?
        .to_string();

    let auth_header = reg
        .password
        .as_ref()
        .map(|pw| format!("Basic {}", B64.encode(format!("opencode:{pw}"))));

    let mut stream = tokio::time::timeout(Duration::from_millis(800), TcpStream::connect(&host_port))
        .await
        .ok()?
        .ok()?;

    let mut req = format!("GET /api/info HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n");
    if let Some(auth) = &auth_header {
        req.push_str(&format!("Authorization: {auth}\r\n"));
    }
    req.push_str("\r\n");

    stream.write_all(req.as_bytes()).await.ok()?;
    let mut resp = Vec::with_capacity(1024);
    let _ = tokio::time::timeout(Duration::from_millis(800), stream.read_to_end(&mut resp)).await;
    let text = String::from_utf8_lossy(&resp);
    let (head, body) = text.split_once("\r\n\r\n")?;
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return None;
    }

    if let Some(expected_pid) = reg.pid {
        if let Ok(info) = serde_json::from_str::<ApiInfo>(body.trim()) {
            if let Some(actual) = info.pid {
                if actual != expected_pid {
                    return None;
                }
            }
        }
    }

    Some(SidecarEndpoint {
        url,
        host_port,
        auth_header,
    })
}

pub async fn ensure_sidecar() -> Result<SidecarEndpoint, String> {
    // Default: run the Rust server in this process. The external CLI is opt-in only,
    // for developers who explicitly point OPENCODE_CLI_BIN at a build.
    if std::env::var_os("OPENCODE_CLI_BIN").filter(|v| !v.is_empty()).is_none() {
        return start_embedded().await;
    }
    ensure_external_sidecar().await
}

async fn start_embedded() -> Result<SidecarEndpoint, String> {
    let directory = std::env::var("OPENCODE_DIRECTORY")
        .ok()
        .filter(|d| !d.is_empty())
        .or_else(|| std::env::current_dir().ok().map(|p| p.to_string_lossy().to_string()))
        .unwrap_or_else(|| ".".into())
        .replace('\\', "/");
    let tmp = std::env::var("TEMP")
        .or_else(|_| std::env::var("TMPDIR"))
        .unwrap_or_else(|_| "/tmp".into())
        .replace('\\', "/");
    let (url, password) = rust_code_server::serve_in_process(directory, tmp)
        .await
        .map_err(|e| format!("Failed to start embedded server: {e}"))?;
    let host_port = url
        .strip_prefix("http://")
        .unwrap_or(&url)
        .trim_end_matches('/')
        .to_string();
    Ok(SidecarEndpoint {
        auth_header: Some(format!("Basic {}", B64.encode(format!("opencode:{password}")))),
        host_port,
        url,
    })
}

async fn ensure_external_sidecar() -> Result<SidecarEndpoint, String> {
    let reg_path = service_registration_path();

    if let Ok(text) = std::fs::read_to_string(&reg_path) {
        if let Ok(reg) = serde_json::from_str::<ServiceRegistration>(&text) {
            if let Some(ep) = probe_service(&reg).await {
                return Ok(ep);
            }
        }
    }

    let cli = resolve_cli_binary().ok_or_else(|| {
        "OpenCode CLI binary (opencode-cli.exe) not found. Install OpenCode or set OPENCODE_CLI_BIN."
            .to_string()
    })?;

    let mut cmd = Command::new(&cli);
    cmd.args(["serve", "--service"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        const DETACHED_PROCESS: u32 = 0x00000008;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }

    cmd.spawn()
        .map_err(|e| format!("Failed to start {}: {e}", cli.display()))?;

    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(&reg_path) {
            if let Ok(reg) = serde_json::from_str::<ServiceRegistration>(&text) {
                if let Some(ep) = probe_service(&reg).await {
                    return Ok(ep);
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    Err("Timed out waiting for OpenCode background service to start".to_string())
}
