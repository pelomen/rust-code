use crate::sidecar::SidecarEndpoint;
use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::Incoming;
use hyper::header::{HeaderValue, AUTHORIZATION, CONNECTION, HOST, UPGRADE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use include_dir::{include_dir, Dir};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

static RENDERER_DIST: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/renderer-dist");

type RespBody = BoxBody<Bytes, hyper::Error>;

fn empty_body() -> RespBody {
    Empty::<Bytes>::new().map_err(|never| match never {}).boxed()
}

fn full_body(data: impl Into<Bytes>) -> RespBody {
    Full::new(data.into()).map_err(|never| match never {}).boxed()
}

fn mime_for(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" | "cjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "webmanifest" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "wasm" => "application/wasm",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        _ => "application/octet-stream",
    }
}

pub async fn start_static_server() -> Result<u16, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("Failed to bind UI server: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            let io = TokioIo::new(stream);
            tokio::spawn(async move {
                let svc = service_fn(|req: Request<Incoming>| async move {
                    Ok::<_, Infallible>(serve_static(req.uri().path()))
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    Ok(port)
}

fn serve_static(raw_path: &str) -> Response<RespBody> {
    let clean = raw_path.trim_start_matches('/');
    let rel = if clean.is_empty() { "index.html" } else { clean };

    let asset = RENDERER_DIST
        .get_file(rel)
        .or_else(|| RENDERER_DIST.get_file("index.html"));

    match asset {
        Some(file) => {
            let file_path = file.path().to_string_lossy();
            let cache = if file_path.starts_with("assets/") || file_path.starts_with("assets\\") {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache"
            };
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", mime_for(&file_path))
                .header("cache-control", cache)
                .header("access-control-allow-origin", "*")
                .body(full_body(Bytes::from_static(file.contents())))
                .unwrap()
        }
        None => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(empty_body())
            .unwrap(),
    }
}

pub async fn start_sidecar_proxy(endpoint: Arc<RwLock<Option<SidecarEndpoint>>>) -> Result<u16, String> {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .map_err(|e| format!("Failed to bind sidecar proxy: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            let ep_ref = Arc::clone(&endpoint);
            let io = TokioIo::new(stream);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let ep_ref = Arc::clone(&ep_ref);
                    async move { Ok::<_, Infallible>(proxy_request(req, ep_ref).await) }
                });
                let _ = http1::Builder::new()
                    .preserve_header_case(true)
                    .title_case_headers(true)
                    .serve_connection(io, svc)
                    .with_upgrades()
                    .await;
            });
        }
    });

    Ok(port)
}

fn cors_headers(builder: hyper::http::response::Builder) -> hyper::http::response::Builder {
    builder
        .header("access-control-allow-origin", "*")
        .header("access-control-allow-methods", "GET, POST, PUT, PATCH, DELETE, OPTIONS")
        .header("access-control-allow-headers", "*, authorization, content-type")
        .header("access-control-max-age", "7200")
}

async fn proxy_request(
    mut req: Request<Incoming>,
    endpoint_lock: Arc<RwLock<Option<SidecarEndpoint>>>,
) -> Response<RespBody> {
    if req.method() == Method::OPTIONS {
        return cors_headers(Response::builder().status(StatusCode::NO_CONTENT))
            .body(empty_body())
            .unwrap();
    }

    let Some(ep) = endpoint_lock.read().unwrap().clone() else {
        return cors_headers(Response::builder().status(StatusCode::SERVICE_UNAVAILABLE))
            .body(full_body("Sidecar not ready"))
            .unwrap();
    };

    let is_upgrade = req
        .headers()
        .get(UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);

    if is_upgrade {
        return proxy_websocket(req, ep).await;
    }

    let Ok(stream) = TcpStream::connect(&ep.host_port).await else {
        return cors_headers(Response::builder().status(StatusCode::BAD_GATEWAY))
            .body(full_body("Failed to connect to OpenCode service"))
            .unwrap();
    };

    let io = TokioIo::new(stream);
    let Ok((mut sender, conn)) = hyper::client::conn::http1::handshake(io).await else {
        return cors_headers(Response::builder().status(StatusCode::BAD_GATEWAY))
            .body(full_body("Upstream handshake failed"))
            .unwrap();
    };

    tokio::spawn(async move {
        let _ = conn.await;
    });

    if let Ok(host_val) = HeaderValue::from_str(&ep.host_port) {
        req.headers_mut().insert(HOST, host_val);
    }
    if let Some(auth) = &ep.auth_header {
        if let Ok(auth_val) = HeaderValue::from_str(auth) {
            req.headers_mut().insert(AUTHORIZATION, auth_val);
        }
    }

    match sender.send_request(req).await {
        Ok(mut resp) => {
            let headers = resp.headers_mut();
            headers.insert("access-control-allow-origin", HeaderValue::from_static("*"));
            headers.insert(
                "access-control-allow-headers",
                HeaderValue::from_static("*, authorization, content-type"),
            );
            headers.insert("access-control-max-age", HeaderValue::from_static("7200"));
            resp.map(|body| body.boxed())
        }
        Err(err) => cors_headers(Response::builder().status(StatusCode::BAD_GATEWAY))
            .body(full_body(format!("Upstream error: {err}")))
            .unwrap(),
    }
}

async fn proxy_websocket(req: Request<Incoming>, ep: SidecarEndpoint) -> Response<RespBody> {
    let Ok(mut upstream) = TcpStream::connect(&ep.host_port).await else {
        return Response::builder()
            .status(StatusCode::BAD_GATEWAY)
            .body(empty_body())
            .unwrap();
    };

    let path = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let mut raw_req = format!("{} {} HTTP/1.1\r\nHost: {}\r\n", req.method(), path, ep.host_port);
    for (name, val) in req.headers() {
        if name == HOST || name == AUTHORIZATION {
            continue;
        }
        if let Ok(v) = val.to_str() {
            raw_req.push_str(&format!("{}: {}\r\n", name.as_str(), v));
        }
    }
    if let Some(auth) = &ep.auth_header {
        raw_req.push_str(&format!("Authorization: {auth}\r\n"));
    }
    if !req.headers().contains_key(CONNECTION) {
        raw_req.push_str("Connection: Upgrade\r\n");
    }
    raw_req.push_str("\r\n");

    if upstream.write_all(raw_req.as_bytes()).await.is_err() {
        return Response::builder()
            .status(StatusCode::BAD_GATEWAY)
            .body(empty_body())
            .unwrap();
    }

    let mut head_buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 1024];
    let head_end;
    loop {
        match upstream.read(&mut tmp).await {
            Ok(0) | Err(_) => {
                return Response::builder()
                    .status(StatusCode::BAD_GATEWAY)
                    .body(empty_body())
                    .unwrap();
            }
            Ok(n) => {
                head_buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = head_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    head_end = pos + 4;
                    break;
                }
                if head_buf.len() > 16384 {
                    return Response::builder()
                        .status(StatusCode::BAD_GATEWAY)
                        .body(empty_body())
                        .unwrap();
                }
            }
        }
    }

    let head_str = String::from_utf8_lossy(&head_buf[..head_end]);
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .and_then(|c| StatusCode::from_u16(c).ok())
        .unwrap_or(StatusCode::SWITCHING_PROTOCOLS);

    let mut builder = Response::builder().status(status_code);
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            builder = builder.header(k.trim(), v.trim());
        }
    }

    let leftover = head_buf[head_end..].to_vec();
    tokio::spawn(async move {
        if let Ok(upgraded) = hyper::upgrade::on(req).await {
            let mut client_io = TokioIo::new(upgraded);
            if !leftover.is_empty() {
                let _ = client_io.write_all(&leftover).await;
            }
            let _ = tokio::io::copy_bidirectional(&mut client_io, &mut upstream).await;
        }
    });

    builder.body(empty_body()).unwrap()
}
