//! rustsync: a native Exchange ActiveSync gateway (the server binary).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use tracing_subscriber::EnvFilter;

use rustsync::auth::{CachedAuthenticator, ImapAuthenticator};
use rustsync::config::Config;
use rustsync::http::{AppState, router};
use rustsync::imap::ImapConnector;
use rustsync::smtp::SmtpClient;
use rustsync::state::StateStore;

const USAGE: &str = "usage: rustsync [--config <path>] | --version";
const DEFAULT_CONFIG: &str = "/etc/rustsync/rustsync.toml";

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut config_path = PathBuf::from(DEFAULT_CONFIG);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" => {
                println!("rustsync {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--config" | "-c" => {
                let Some(p) = args.next() else {
                    eprintln!("{USAGE}");
                    return ExitCode::FAILURE;
                };
                config_path = PathBuf::from(p);
            }
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::FAILURE;
            }
        }
    }

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let config = match Config::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: {e}", config_path.display());
            return ExitCode::FAILURE;
        }
    };

    let runtime = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("cannot start runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(serve(config)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            ExitCode::FAILURE
        }
    }
}

async fn serve(config: Config) -> std::io::Result<()> {
    let store = StateStore::open(&config.state.path)
        .map_err(|e| std::io::Error::other(format!("{}: {e}", config.state.path.display())))?;
    let auth = CachedAuthenticator::new(
        ImapAuthenticator::new(config.imap.clone()),
        Duration::from_secs(config.auth.cache_ttl),
    )
    .map_err(std::io::Error::other)?;
    let state = AppState {
        auth: Arc::new(auth),
        state: store,
        mail: Arc::new(ImapConnector::new(config.imap.clone())),
        smtp: Arc::new(SmtpClient::new(config.smtp())),
    };
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    tracing::info!(
        "rustsync {} listening on {}",
        env!("CARGO_PKG_VERSION"),
        config.listen
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
            tracing::info!("shutting down");
        })
        .await
}
