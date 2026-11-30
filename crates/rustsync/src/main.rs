//! rustsync: a native Exchange ActiveSync gateway (the server binary).

use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use tracing_subscriber::EnvFilter;

use rustsync::auth::{CachedAuthenticator, ImapAuthenticator};
use rustsync::config::{Config, PushConfig};
use rustsync::dav::DavStore;
use rustsync::dav::client::DavClient;
use rustsync::http::{AppState, router};
use rustsync::imap::ImapConnector;
use rustsync::push::Push;
use rustsync::smtp::SmtpClient;
use rustsync::state::StateStore;

const USAGE: &str = "usage: rustsync [--config <path>] [--check-config] | --version";
const DEFAULT_CONFIG: &str = "/etc/rustsync/rustsync.toml";

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut config_path = PathBuf::from(DEFAULT_CONFIG);
    let mut check_only = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" => {
                println!("rustsync {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--check-config" => check_only = true,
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

    let config = match Config::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: {e}", config_path.display());
            return ExitCode::FAILURE;
        }
    };
    if check_only {
        println!("{}: ok", config_path.display());
        return ExitCode::SUCCESS;
    }

    // Under systemd the journal adds its own timestamps, and colour codes
    // would end up in the log lines that the fail2ban filter reads.
    let journal = std::env::var_os("JOURNAL_STREAM").is_some();
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(!journal && std::io::stdout().is_terminal());
    if journal {
        builder.without_time().init();
    } else {
        builder.init();
    }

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
    let dav: Option<Arc<dyn DavStore>> = match &config.dav {
        Some(d) => Some(Arc::new(DavClient::new(d).map_err(std::io::Error::other)?)),
        None => None,
    };
    let state = AppState {
        auth: Arc::new(auth),
        state: store,
        mail: Arc::new(ImapConnector::new(config.imap.clone())),
        smtp: Arc::new(SmtpClient::new(config.smtp())),
        push: Arc::new(Push::new(PushConfig {
            dav_poll_interval: config
                .dav
                .as_ref()
                .map_or(config.push.dav_poll_interval, |d| d.poll_interval),
            ..config.push.clone()
        })),
        dav,
        gal: Arc::default(),
        sieve: config.sieve.clone().map(|c| {
            Arc::new(rustsync::sieve::ManageSieve::new(c)) as Arc<dyn rustsync::sieve::ScriptStore>
        }),
        autodiscover_url: config.autodiscover.url.clone(),
    };
    let push = Arc::clone(&state.push);
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    tracing::info!(
        "rustsync {} listening on {}",
        env!("CARGO_PKG_VERSION"),
        config.listen
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            tracing::info!("shutting down");
            // Waiting Pings answer at once instead of holding shutdown for
            // up to an hour; devices simply Ping again.
            push.shutdown();
        })
        .await
}

/// Resolves on Ctrl-C or SIGTERM (systemd stop).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(e) => {
                tracing::warn!("cannot listen for SIGTERM: {e}");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
