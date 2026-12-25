//! Entry point: `tronsave-mcp [http|stdio|healthcheck|docs]`.
use serde_json::json;
use std::io::{Read, Write};
use std::process::ExitCode;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tronsave_mcp::app::App;
use tronsave_mcp::config::Config;
use tronsave_mcp::{docs, health, http, log, stdio};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

async fn terminated() {
    match (signal(SignalKind::interrupt()), signal(SignalKind::terminate())) {
        (Ok(mut interrupt), Ok(mut terminate)) => {
            tokio::select! { _ = interrupt.recv() => {}, _ = terminate.recv() => {} }
        }
        _ => std::future::pending().await,
    }
}

/// Dual-stack where available, like the platform default.
async fn listen(port: u16) -> Result<TcpListener, String> {
    match TcpListener::bind(("::", port)).await {
        Ok(listener) => Ok(listener),
        Err(_) => TcpListener::bind(("0.0.0.0", port)).await.map_err(|e| format!("cannot listen on port {port}: {e}")),
    }
}

async fn run_http(config: Config) -> Result<(), String> {
    let app = App::new(config).map_err(|e| e.to_string())?;
    let config = &app.config;
    let listener = listen(config.port).await?;
    if let Some(port) = config.health_port {
        let host = config.health_host.as_str();
        let health = TcpListener::bind((host, port)).await;
        let health = health.map_err(|e| format!("cannot listen on {host}:{port}: {e}"))?;
        tokio::spawn(health::serve(app.clone(), health));
    }
    log::info(
        "TronSave MCP streamable server started",
        || json!({ "port": config.port, "name": config.server_name, "version": config.server_version }),
    );
    http::serve(app.clone(), listener, async {
        terminated().await;
        log::info("Shutting down server", || json!({}));
    })
    .await;
    Ok(())
}

async fn run_stdio(config: Config) -> Result<(), String> {
    let app = App::new(config).map_err(|e| e.to_string())?;
    stdio::serve(app, terminated()).await.map_err(|e| e.to_string())
}

/// Container health probe: `/health` of the health listener when there is one, else `/healthz`.
fn healthcheck(config: &Config) -> std::io::Result<bool> {
    let (port, path) = config.health_port.map_or((config.port, "/healthz"), |port| (port, "/health"));
    let timeout = Some(Duration::from_secs(4));
    let mut socket = std::net::TcpStream::connect(("127.0.0.1", port))?;
    socket.set_read_timeout(timeout)?;
    socket.set_write_timeout(timeout)?;
    socket.write_all(format!("GET {path} HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n").as_bytes())?;
    let mut status = [0; 12];
    socket.read_exact(&mut status)?;
    Ok(&status == b"HTTP/1.1 200")
}

fn start(stdio: bool) -> Result<(), String> {
    let config = Config::from_env(stdio)?;
    log::init(&config);
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let result = runtime.block_on(async { if stdio { run_stdio(config).await } else { run_http(config).await } });
    if let Err(e) = &result {
        log::error("Failed to run server", || json!({ "error": e }));
    }
    log::flush();
    // A blocked stdin read must not keep the process alive.
    runtime.shutdown_background();
    result
}

fn main() -> ExitCode {
    let command = std::env::args().nth(1);
    let result = match command.as_deref() {
        None | Some("http") => start(false),
        Some("stdio") => start(true),
        Some("healthcheck") => match Config::from_env(false).as_ref().map(healthcheck) {
            Ok(Ok(true)) => Ok(()),
            _ => Err("unhealthy".into()),
        },
        Some("docs") => docs::files()
            .into_iter()
            .try_for_each(|(path, content)| std::fs::write(path, content).map_err(|e| format!("{path}: {e}"))),
        Some(other) => Err(format!("unknown command `{other}` (expected http, stdio, healthcheck or docs)")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("tronsave-mcp: {e}");
            ExitCode::FAILURE
        }
    }
}
