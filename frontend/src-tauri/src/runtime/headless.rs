//! `matchwise daemon`: the agent and the Telegram bot as a service, with no window and no Tauri app.
//!
//! Boot order: configuration → single-instance lock → database → apply configuration → recovery → agent →
//! Telegram → admin listener. Shutdown runs in reverse. `--once` stops after one scheduler tick and `--dry-run`
//! validates and opens everything without starting a worker or sending anything.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hyper::service::{make_service_fn, service_fn};
use hyper::{Body, Request, Response, StatusCode};
use sqlx::SqlitePool;

use super::config::{self, RuntimeConfig};
use super::{provision, recovery};
use crate::agent::scheduler::AgentRuntime;
use crate::telegram::api::HttpTelegramApi;
use crate::telegram::supervisor::{Supervisor, SupervisorConfig};
use crate::telegram::worker::{SupState, TelegramRuntime};

/// `EX_TEMPFAIL`: another daemon already owns this database.
pub const EXIT_LOCKED: i32 = 75;

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub config: Option<std::path::PathBuf>,
    pub once: bool,
    pub dry_run: bool,
}

#[cfg(unix)]
pub struct InstanceLock {
    _file: std::fs::File,
}

#[cfg(unix)]
impl InstanceLock {
    pub fn acquire(data_dir: &Path) -> Result<Self, String> {
        use std::os::unix::io::AsRawFd;
        std::fs::create_dir_all(data_dir).map_err(|error| format!("{}: {error}", data_dir.display()))?;
        let path = data_dir.join("matchwise.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(&path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(format!("{} is held by another matchwise process", path.display()));
        }
        Ok(Self { _file: file })
    }
}

#[cfg(not(unix))]
pub struct InstanceLock;

#[cfg(not(unix))]
impl InstanceLock {
    pub fn acquire(_data_dir: &Path) -> Result<Self, String> {
        Err("matchwise daemon is only supported on Linux".into())
    }
}

#[derive(Clone)]
struct Health {
    pool: SqlitePool,
    agent: Arc<AgentRuntime>,
    telegram: Arc<TelegramRuntime>,
    workers: bool,
}

/// The named reasons the daemon is not healthy; empty means healthy.
async fn unhealthy_reasons(health: &Health) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if sqlx::query("SELECT 1").execute(&health.pool).await.is_err() {
        reasons.push("database_unreachable");
    }
    if health.workers {
        if !health.agent.is_running().await {
            reasons.push("agent_stopped");
        }
        match health.telegram.sup_state() {
            SupState::Running if health.telegram.status().running => {}
            SupState::Fatal => reasons.push("telegram_fatal"),
            SupState::Backoff => reasons.push("telegram_backoff"),
            SupState::Starting => reasons.push("telegram_starting"),
            _ => reasons.push("telegram_stopped"),
        }
    }
    reasons
}

async fn handle(health: Health, request: Request<Body>) -> Result<Response<Body>, hyper::Error> {
    let response = match request.uri().path() {
        "/healthz" => {
            let reasons = unhealthy_reasons(&health).await;
            if reasons.is_empty() {
                Response::new(Body::from("ok\n"))
            } else {
                let mut response = Response::new(Body::from(format!("unhealthy: {}\n", reasons.join(","))));
                *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
                response
            }
        }
        "/metrics" => {
            let status = health.telegram.status();
            let state = health.telegram.sup_state();
            let mut text = String::new();
            let mut line = |name: &str, help: &str, value: u64| {
                text.push_str(&format!("# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}\n"));
            };
            line("matchwise_telegram_up", "1 when the Telegram worker is running", u64::from(state == SupState::Running && status.running));
            line("matchwise_telegram_processed_updates", "Updates handled since start", status.processed_updates);
            line("matchwise_telegram_sent_messages", "Outbox messages delivered since start", status.sent_messages);
            line("matchwise_telegram_blocked_users", "Blocked-bot events since start", status.blocked_users);
            line("matchwise_telegram_rate_limited", "Telegram 429 responses since start", status.rate_limited);
            line("matchwise_telegram_conflicts", "Telegram 409 responses since start", status.conflicts);
            text.push_str("# HELP matchwise_telegram_state Supervisor state (1 for the current state)\n# TYPE matchwise_telegram_state gauge\n");
            for name in ["stopped", "starting", "running", "backoff", "fatal"] {
                text.push_str(&format!("matchwise_telegram_state{{state=\"{name}\"}} {}\n", u8::from(state.as_str() == name)));
            }
            let mut response = Response::new(Body::from(text));
            response.headers_mut().insert(hyper::header::CONTENT_TYPE, "text/plain; version=0.0.4".parse().unwrap());
            response
        }
        _ => {
            let mut response = Response::new(Body::from("not found\n"));
            *response.status_mut() = StatusCode::NOT_FOUND;
            response
        }
    };
    Ok(response)
}

fn serve_health(addr: std::net::SocketAddr, health: Health, cancel: tokio_util::sync::CancellationToken) -> Result<tokio::task::JoinHandle<()>, String> {
    let builder = hyper::Server::try_bind(&addr).map_err(|error| format!("admin listener {addr}: {error}"))?;
    let service = make_service_fn(move |_| {
        let health = health.clone();
        async move { Ok::<_, hyper::Error>(service_fn(move |request| handle(health.clone(), request))) }
    });
    let server = builder
        .http1_only(true)
        .serve(service)
        .with_graceful_shutdown(async move { cancel.cancelled().await });
    Ok(tokio::spawn(async move {
        if let Err(error) = server.await {
            log::error!("admin listener stopped: {error}");
        }
    }))
}

pub fn run_headless(options: Options) -> i32 {
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("matchwise daemon: could not start the runtime: {error}");
            return 1;
        }
    };
    runtime.block_on(daemon(options))
}

async fn wait_for_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler");
    tokio::select! {
        _ = term.recv() => log::info!("SIGTERM received"),
        _ = int.recv() => log::info!("SIGINT received"),
    }
}

/// Everything that must be true before the first worker starts. Returns the validated configuration.
fn load_checked(options: &Options, env: &BTreeMap<String, String>) -> Result<RuntimeConfig, String> {
    let loaded = config::load(options.config.as_deref(), env);
    let mut errors: Vec<String> = loaded.errors().map(|issue| issue.message.clone()).collect();
    for issue in loaded.config.validate(env) {
        if issue.is_error() && !errors.contains(&issue.message) {
            errors.push(issue.message);
        }
    }
    if !errors.is_empty() {
        return Err(format!("refusing to start:\n  - {}", errors.join("\n  - ")));
    }
    Ok(loaded.config)
}

async fn daemon(options: Options) -> i32 {
    let env = config::env_from_process();
    let config = match load_checked(&options, &env) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("matchwise daemon: {error}");
            return 78;
        }
    };
    let level = match config.level() {
        Ok(level) => level,
        Err(error) => {
            eprintln!("matchwise daemon: {error}");
            return 78;
        }
    };
    let token = match config.telegram_token(&env) {
        Ok(Some(token)) => token,
        _ => {
            eprintln!("matchwise daemon: no Telegram bot token");
            return 78;
        }
    };

    let _lock = match InstanceLock::acquire(&config.server.data_dir) {
        Ok(lock) => lock,
        Err(error) => {
            eprintln!("matchwise daemon: {error}");
            return EXIT_LOCKED;
        }
    };

    if let Err(error) = config::export_db_key_from_file(&config.server.data_dir, &env) {
        eprintln!("matchwise daemon: {error}");
        return 1;
    }
    if let Some(key) = config.api_key(&env) {
        std::env::set_var("MATCHWISE_AI_API_KEY", key);
    }
    crate::ai::backend::set_app_data_dir(config.server.data_dir.clone());

    let manager = match provision::open_and_seed(&config).await {
        Ok(manager) => manager,
        Err(error) => {
            eprintln!("matchwise daemon: {error}");
            return 1;
        }
    };
    let pool = manager.pool().clone();

    if provision::is_cloud(&config) {
        let consented = crate::ai::settings::load_consent(&pool)
            .await
            .ok()
            .flatten()
            .map(|consent| consent.version >= crate::ai::settings::CLOUD_CONSENT_VERSION)
            .unwrap_or(false);
        if !consented {
            eprintln!("matchwise daemon: cloud processing is not consented in the database; run `matchwise provision --accept-cloud-processing`");
            let _ = manager.cleanup().await;
            return 78;
        }
    }

    if let Err(error) = provision::apply_config(&pool, &config, level).await {
        eprintln!("matchwise daemon: could not apply configuration: {error}");
        let _ = manager.cleanup().await;
        return 1;
    }
    match recovery::recover(&pool).await {
        Ok(done) => log::info!(
            "recovery: {} interrupted runs, {} orphaned work items",
            done.interrupted_runs,
            done.cleared_work
        ),
        Err(error) => {
            eprintln!("matchwise daemon: recovery failed: {error}");
            let _ = manager.cleanup().await;
            return 1;
        }
    }

    if options.dry_run {
        println!("dry run: configuration valid, database opened, nothing started");
        let _ = manager.cleanup().await;
        return 0;
    }

    if options.once {
        let code = match crate::agent::scheduler::run_once(&pool).await {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("matchwise daemon: tick failed: {error}");
                1
            }
        };
        let _ = manager.cleanup().await;
        return code;
    }

    let agent = Arc::new(AgentRuntime::default());
    agent.start(pool.clone()).await;
    let api = Arc::new(HttpTelegramApi::with_base(&config.telegram.api_base, &token));
    let photos = crate::mm::photo_repo::photos_dir(&config.server.data_dir);
    let supervisor = Supervisor::spawn(
        pool.clone(),
        api,
        photos,
        SupervisorConfig::new(config.telegram.admin_chat_id, config.telegram.alerts),
    );
    let telegram = supervisor.runtime();

    let health = Health { pool: pool.clone(), agent: agent.clone(), telegram: telegram.clone(), workers: true };
    let cancel = tokio_util::sync::CancellationToken::new();
    let listener = match config
        .server
        .admin_addr
        .parse()
        .map_err(|error| format!("{error}"))
        .and_then(|addr| serve_health(addr, health, cancel.clone()))
    {
        Ok(handle) => handle,
        Err(error) => {
            eprintln!("matchwise daemon: {error}");
            supervisor.stop().await;
            agent.stop().await;
            let _ = manager.cleanup().await;
            return 1;
        }
    };
    log::info!("matchwise daemon ready; admin listener on {}", config.server.admin_addr);

    wait_for_signal().await;

    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), listener).await;
    supervisor.stop().await;
    agent.stop().await;
    let _ = manager.cleanup().await;
    log::info!("matchwise daemon stopped");
    0
}
