use rust_code_server::{build_router, bootstrap, random_password, state_dir, write_service_registration, VERSION};
use std::net::SocketAddr;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

struct Args {
    service: bool,
    port: Option<u16>,
    directory: Option<String>,
}

fn parse_args() -> Args {
    let mut args = Args { service: false, port: None, directory: None };
    let mut argv = std::env::args().skip(1);
    while let Some(arg) = argv.next() {
        match arg.as_str() {
            "serve" => {}
            "--service" => args.service = true,
            "--port" => args.port = argv.next().and_then(|v| v.parse().ok()),
            "--directory" => args.directory = argv.next(),
            other => {
                if let Some(port) = other.strip_prefix("--port=") {
                    args.port = port.parse().ok();
                }
            }
        }
    }
    args
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> anyhow::Result<()> {
    let args = parse_args();

    let directory = args
        .directory
        .or_else(|| std::env::var("OPENCODE_DIRECTORY").ok())
        .unwrap_or_else(|| std::env::current_dir().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|_| ".".into()));
    let directory = directory.replace('\\', "/");

    let tmp = std::env::var("TEMP")
        .or_else(|_| std::env::var("TMPDIR"))
        .unwrap_or_else(|_| "/tmp".into())
        .replace('\\', "/");

    let bind_addr: SocketAddr = match (args.port, std::env::var("RUST_CODE_LISTEN").ok()) {
        (Some(port), _) => format!("127.0.0.1:{port}").parse()?,
        (None, Some(listen)) if !args.service => listen.parse()?,
        _ => "127.0.0.1:0".parse()?,
    };
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    let port = listener.local_addr()?.port();
    let url = format!("http://127.0.0.1:{port}");

    let password = if args.service {
        Some(std::env::var("RUST_CODE_PASSWORD").unwrap_or_else(|_| random_password()))
    } else {
        std::env::var("RUST_CODE_PASSWORD").ok()
    };

    let registration_path = if args.service {
        Some(write_service_registration(&url, password.as_deref().unwrap_or(""))?)
    } else {
        None
    };

    let state = bootstrap(directory, tmp, url.clone(), password)?;
    let app = build_router(state);

    println!("rust-code-server {VERSION} listening on {url} (service mode: {})", args.service);
    if let Some(path) = &registration_path {
        println!("registered service at {}", path.display());
    }
    println!("state dir: {}", state_dir().display());

    let server = axum::serve(listener, app);
    tokio::select! {
        result = server => result?,
        _ = tokio::signal::ctrl_c() => {
            if let Some(path) = &registration_path {
                std::fs::remove_file(path).ok();
            }
        }
    }
    Ok(())
}
