use std::io::IsTerminal;
use std::time::Duration;

use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

use poe_trade_tracker_adapter::config::AppConfig;
use poe_trade_tracker_adapter::{build_app, connect_database};

/// Leave time to close the database after open requests finish, inside the
/// 10 seconds container platforms allow between SIGTERM and SIGKILL.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(7);

#[tokio::main]
async fn main() {
    // `poe-trade-tracker openapi` prints the API spec; scripts/gen-openapi.sh writes it to openapi.json.
    if std::env::args().nth(1).as_deref() == Some("openapi") {
        print!(
            "{}",
            poe_trade_tracker_adapter::inbound::http::api::spec_json()
        );
        return;
    }
    // The runtime image has no shell or curl, so its container healthcheck is the binary itself.
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        std::process::exit(i32::from(!healthy()));
    }
    dotenvy::dotenv().ok();

    let filter = match std::env::var("RUST_LOG") {
        Ok(v) if !v.trim().is_empty() => EnvFilter::try_new(v.trim()),
        _ => Ok(EnvFilter::new("info")),
    };
    let filter = filter.unwrap_or_else(|e| {
        eprintln!("invalid RUST_LOG: {e}");
        std::process::exit(2);
    });
    // Colours only on a terminal: log collectors would show the escape codes.
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(std::io::stdout().is_terminal())
        .init();

    tracing::info!("poe-trade-tracker {}", env!("CARGO_PKG_VERSION"));

    let config = match AppConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            for problem in e.problems() {
                tracing::error!("invalid configuration: {problem}");
            }
            std::process::exit(2);
        }
    };
    tracing::info!("settings: {}", config.summary());

    if let Some(dir) = config.database_dir()
        && let Err(e) = std::fs::create_dir_all(dir)
    {
        tracing::warn!("could not create {}: {e}", dir.display());
    }

    let pool = match connect_database(&config.database_path).await {
        Ok(pool) => pool,
        Err(e) => fail(&format!("could not open the database: {e}")),
    };
    let app = match build_app(pool.clone(), &config) {
        Ok(app) => app,
        Err(e) => fail(&format!("could not start the app: {e}")),
    };

    let listener = match TcpListener::bind(config.bind).await {
        Ok(listener) => listener,
        Err(e) => fail(&format!("could not bind {}: {e}", config.bind)),
    };
    tracing::info!("listening on {}", config.bind);

    // After a stop signal, open requests get DRAIN_TIMEOUT to finish.
    let (stopping_tx, mut stopping) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown_signal().await;
        tracing::info!("shutting down");
        let _ = stopping_tx.send(true);
    });

    let mut graceful = stopping.clone();
    let server = axum::serve(
        listener,
        app.router
            .clone()
            .into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = graceful.wait_for(|s| *s).await;
    });
    let drain_deadline = async {
        let _ = stopping.wait_for(|s| *s).await;
        tokio::time::sleep(DRAIN_TIMEOUT).await;
    };
    tokio::select! {
        result = server => result.expect("server error"),
        () = drain_deadline => tracing::warn!("requests still open after {DRAIN_TIMEOUT:?}; closing anyway"),
    }

    app.shutdown().await;
    // Closing checkpoints SQLite's write-ahead log.
    pool.close().await;
    tracing::info!("stopped");
}

/// `GET /healthz` on the local port, with plain std so the check stays cheap.
/// The whole probe gets one deadline, so a server that trickles bytes can't hang it.
fn healthy() -> bool {
    use std::io::{Read, Write};
    use std::time::Instant;
    let deadline = Instant::now() + Duration::from_secs(4);
    let port = std::env::var("PORT").unwrap_or_else(|_| "8080".into());
    let Ok(addr) = format!("127.0.0.1:{}", port.trim()).parse() else {
        return false;
    };
    let left = || deadline.checked_duration_since(Instant::now());
    let Some(budget) = left() else { return false };
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, budget) else {
        return false;
    };
    let request = "GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    let mut status = [0_u8; 12];
    let mut filled = 0;
    let _ = stream.set_write_timeout(left());
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    while filled < status.len() {
        let Some(budget) = left() else { return false };
        let _ = stream.set_read_timeout(Some(budget));
        match stream.read(&mut status[filled..]) {
            Ok(0) | Err(_) => return false,
            Ok(n) => filled += n,
        }
    }
    &status == b"HTTP/1.1 200"
}

/// Startup failures exit with the same code as an invalid configuration.
fn fail(message: &str) -> ! {
    tracing::error!("{message}");
    std::process::exit(2);
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}
