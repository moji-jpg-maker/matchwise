//! `matchwise daemon`: the agent and the Telegram bot as a service, with no window and no Tauri app.
//!
//! Boot order: configuration → single-instance lock → database → apply configuration → recovery → agent →
//! Telegram → admin listener. Shutdown runs in reverse. `--once` stops after one scheduler tick and `--dry-run`
//! validates and opens everything without starting a worker or sending anything.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hyper::service::{make_service_fn, service_fn};
use hyper::{Body, Method, Request, Response, StatusCode};
use sqlx::SqlitePool;

use super::config::{self, RuntimeConfig};
use super::{metrics, ops, provision, recovery};
use crate::agent::scheduler::AgentRuntime;
use crate::telegram::api::{HttpTelegramApi, TelegramApi};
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
    /// The staff bot runtime, when the staff bot is enabled.
    staff: Option<Arc<TelegramRuntime>>,
    /// The staff allowlist, so a reload rereads the members along with the rest of the configuration.
    staff_dir: Option<Arc<crate::staff::StaffRuntime>>,
    workers: bool,
    config: Arc<Mutex<RuntimeConfig>>,
    config_path: Option<std::path::PathBuf>,
    /// `None` when the token file is missing or empty: the admin API is disabled.
    token: Option<Arc<String>>,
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
        push_telegram_reasons(&mut reasons, &health.telegram, "telegram");
        if let Some(staff) = &health.staff {
            push_telegram_reasons(&mut reasons, staff, "staff_telegram");
        }
    }
    reasons
}

fn push_telegram_reasons(reasons: &mut Vec<&'static str>, runtime: &TelegramRuntime, prefix: &'static str) {
    let state = runtime.sup_state();
    match state {
        SupState::Running if runtime.status().running => {}
        SupState::Fatal if prefix == "telegram" => reasons.push("telegram_fatal"),
        SupState::Fatal => reasons.push("staff_telegram_fatal"),
        SupState::Backoff if prefix == "telegram" => reasons.push("telegram_backoff"),
        SupState::Backoff => reasons.push("staff_telegram_backoff"),
        SupState::Starting if prefix == "telegram" => reasons.push("telegram_starting"),
        SupState::Starting => reasons.push("staff_telegram_starting"),
        _ if prefix == "telegram" => reasons.push("telegram_stopped"),
        _ => reasons.push("staff_telegram_stopped"),
    }
}

fn json_response(status: StatusCode, value: serde_json::Value) -> Response<Body> {
    let mut response = Response::new(Body::from(value.to_string()));
    *response.status_mut() = status;
    response.headers_mut().insert(hyper::header::CONTENT_TYPE, "application/json".parse().unwrap());
    response
}

fn text_response(status: StatusCode, body: String, content_type: &str) -> Response<Body> {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(hyper::header::CONTENT_TYPE, content_type.parse().unwrap());
    response
}

/// Length-checked, value-constant-time comparison. The length itself is not secret.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn token_ok(health: &Health, request: &Request<Body>) -> bool {
    let Some(expected) = &health.token else { return false };
    let Some(header) = request.headers().get(hyper::header::AUTHORIZATION) else { return false };
    let Ok(header) = header.to_str() else { return false };
    let Some(presented) = header.strip_prefix("Bearer ") else { return false };
    constant_time_eq(presented.as_bytes(), expected.as_bytes())
}

fn metrics_text(health: &Health, mut text: String) -> String {
    let mut emit = |bot: &str, runtime: &TelegramRuntime| {
        let status = runtime.status();
        let state = runtime.sup_state();
        let label = format!("{{bot=\"{bot}\"}}");
        let mut line = |name: &str, help: &str, value: u64| {
            text.push_str(&format!("# HELP {name} {help}\n# TYPE {name} gauge\n{name}{label} {value}\n"));
        };
        line("matchwise_telegram_up", "1 when the Telegram worker is running", u64::from(state == SupState::Running && status.running));
        line("matchwise_telegram_processed_updates", "Updates handled since start", status.processed_updates);
        line("matchwise_telegram_sent_messages", "Outbox messages delivered since start", status.sent_messages);
        line("matchwise_telegram_blocked_users", "Blocked-bot events since start", status.blocked_users);
        line("matchwise_telegram_rate_limited", "Telegram 429 responses since start", status.rate_limited);
        line("matchwise_telegram_conflicts", "Telegram 409 responses since start", status.conflicts);
        text.push_str("# HELP matchwise_telegram_state Supervisor state (1 for the current state)\n# TYPE matchwise_telegram_state gauge\n");
        for name in ["stopped", "starting", "running", "backoff", "fatal"] {
            text.push_str(&format!("matchwise_telegram_state{{bot=\"{bot}\",state=\"{name}\"}} {}\n", u8::from(state.as_str() == name)));
        }
    };
    emit("candidate", &health.telegram);
    if let Some(staff) = &health.staff {
        emit("staff", staff);
    }
    text
}

async fn admin(health: &Health, request: Request<Body>, path: &str, query: &str) -> Response<Body> {
    if health.token.is_none() {
        return json_response(StatusCode::SERVICE_UNAVAILABLE, serde_json::json!({"error": "admin_api_disabled"}));
    }
    if !token_ok(health, &request) {
        return json_response(StatusCode::UNAUTHORIZED, serde_json::json!({"error": "unauthorized"}));
    }
    let method = request.method().clone();
    match (method.as_str(), path) {
        ("GET", "/v1/status") => {
            let state = health.telegram.sup_state().as_str().to_string();
            match ops::status(&health.pool, &state).await {
                Ok(status) => json_response(StatusCode::OK, serde_json::to_value(status).unwrap_or_default()),
                Err(error) => json_response(StatusCode::INTERNAL_SERVER_ERROR, serde_json::json!({"error": error})),
            }
        }
        ("POST", "/v1/pause") => {
            let body = hyper::body::to_bytes(request.into_body()).await.unwrap_or_default();
            let reason = serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|value| value.get("reason").and_then(|r| r.as_str()).map(str::to_string));
            match ops::pause(&health.pool, ops::Source::AdminApi, reason.as_deref()).await {
                Ok(()) => json_response(StatusCode::OK, serde_json::json!({"paused": true})),
                Err(error) => json_response(StatusCode::UNPROCESSABLE_ENTITY, serde_json::json!({"error": error})),
            }
        }
        ("POST", "/v1/resume") => match ops::resume(&health.pool, ops::Source::AdminApi).await {
            Ok(()) => json_response(StatusCode::OK, serde_json::json!({"paused": false})),
            Err(error) => json_response(StatusCode::INTERNAL_SERVER_ERROR, serde_json::json!({"error": error})),
        },
        ("POST", "/v1/reload") => reload(health).await,
        ("GET", "/v1/spend") => match ops::spend_report(&health.pool).await {
            Ok(spend) => json_response(StatusCode::OK, serde_json::to_value(spend).unwrap_or_default()),
            Err(error) => json_response(StatusCode::INTERNAL_SERVER_ERROR, serde_json::json!({"error": error})),
        },
        ("GET", "/v1/intake") => match crate::intake::repo::counts(&health.pool).await {
            Ok(counts) => {
                let calls_today = crate::intake::repo::calls_today(&health.pool).await.unwrap_or(0);
                json_response(StatusCode::OK, serde_json::json!({"counts": counts, "calls_today": calls_today}))
            }
            Err(error) => json_response(StatusCode::INTERNAL_SERVER_ERROR, serde_json::json!({"error": error})),
        },
        ("GET", "/v1/runs") => {
            let limit = query
                .split('&')
                .find_map(|pair| pair.strip_prefix("limit="))
                .and_then(|value| value.parse::<i64>().ok())
                .unwrap_or(50)
                .clamp(1, 200);
            match runs(&health.pool, limit).await {
                Ok(runs) => json_response(StatusCode::OK, serde_json::Value::Array(runs)),
                Err(error) => json_response(StatusCode::INTERNAL_SERVER_ERROR, serde_json::json!({"error": error})),
            }
        }
        ("POST", _) if path.starts_with("/v1/veto/") => {
            let Ok(run_id) = path.trim_start_matches("/v1/veto/").parse::<i64>() else {
                return json_response(StatusCode::UNPROCESSABLE_ENTITY, serde_json::json!({"error": "run id must be a number"}));
            };
            match ops::veto(&health.pool, run_id, ops::Source::AdminApi).await {
                Ok(changed) => json_response(StatusCode::OK, serde_json::json!({"vetoed": changed})),
                Err(error) => json_response(StatusCode::INTERNAL_SERVER_ERROR, serde_json::json!({"error": error})),
            }
        }
        _ => json_response(StatusCode::NOT_FOUND, serde_json::json!({"error": "not found"})),
    }
}

async fn runs(pool: &SqlitePool, limit: i64) -> Result<Vec<serde_json::Value>, String> {
    let rows: Vec<(i64, String, Option<String>, Option<String>, String, Option<String>)> = sqlx::query_as(
        "SELECT id, status, trigger, stop_reason, created_at, finished_at FROM mm_agent_runs WHERE org_id=? ORDER BY id DESC LIMIT ?",
    )
    .bind(crate::mm::repository::ORG)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|(id, status, trigger, stop_reason, created_at, finished_at)| {
            serde_json::json!({
                "id": id,
                "status": status,
                "trigger": trigger,
                "stop_reason": stop_reason,
                "created_at": created_at,
                "finished_at": finished_at,
            })
        })
        .collect())
}

async fn reload(health: &Health) -> Response<Body> {
    let env = config::env_from_process();
    match reload_config(
        &health.pool,
        &health.config,
        health.config_path.as_deref(),
        health.token.as_ref().map(|token| token.as_str()),
        &env,
        "admin_api",
        None,
        health.staff_dir.as_deref(),
    )
    .await
    {
        Ok(outcome) => json_response(
            StatusCode::OK,
            serde_json::json!({"policy_version": outcome.policy_version, "restart_required": outcome.restart_required}),
        ),
        Err(ReloadError::Invalid(issues)) => json_response(StatusCode::UNPROCESSABLE_ENTITY, serde_json::json!({"issues": issues})),
        Err(ReloadError::Failed(error)) => json_response(StatusCode::INTERNAL_SERVER_ERROR, serde_json::json!({"error": error})),
    }
}

/// What a successful reload changed that only a restart can fully apply.
pub struct ReloadOutcome {
    pub policy_version: u32,
    pub restart_required: Vec<String>,
}

pub enum ReloadError {
    /// The new configuration is invalid; the running one is kept.
    Invalid(Vec<String>),
    /// Applying the new configuration failed.
    Failed(String),
}

/// Re-read the configuration and apply it, then report the fields that need a restart. Shared by the admin API
/// (`/v1/reload`) and the staff bot (`/ops reload`).
pub async fn reload_config(
    pool: &SqlitePool,
    config_cell: &Mutex<RuntimeConfig>,
    config_path: Option<&Path>,
    token: Option<&str>,
    env: &BTreeMap<String, String>,
    detail: &str,
    staff_chat_id: Option<i64>,
    staff: Option<&crate::staff::StaffRuntime>,
) -> Result<ReloadOutcome, ReloadError> {
    let loaded = config::load(config_path, env);
    let mut errors: Vec<String> = loaded.errors().map(|issue| issue.message.clone()).collect();
    let effective = super::overrides::effective(&loaded.config, pool)
        .await
        .map_err(|error| ReloadError::Failed(error))?;
    let stored_key = crate::ai::settings::resolve_key(pool).await.ok().flatten().is_some();
    for issue in effective.validate_with_key(env, stored_key) {
        if issue.is_error() && !errors.contains(&issue.message) {
            errors.push(issue.message);
        }
    }
    if !errors.is_empty() {
        return Err(ReloadError::Invalid(errors));
    }
    let new = effective;
    let level = new.level().map_err(|error| ReloadError::Invalid(vec![error]))?;
    let old = config_cell.lock().map(|c| c.clone()).unwrap_or_default();
    if let Err(error) = provision::apply_config(pool, &new, level).await {
        return Err(ReloadError::Failed(error));
    }
    crate::telegram::match_chat::configure(loaded.config.introductions.chat_window_hours);
    match staff_chat_id {
        Some(chat) => {
            crate::mm::repository::MmRepository::audit_as_staff(
                pool,
                matchmaking_core::autonomy::Actor::Operator,
                "config_reloaded",
                "config",
                if staff_chat_id.is_some() { "staff_bot" } else { "runtime" },
                Some(detail),
                chat,
            )
            .await
        }
        None => {
            crate::mm::repository::MmRepository::audit_as(
                pool,
                matchmaking_core::autonomy::Actor::Operator,
                "config_reloaded",
                "config",
                "runtime",
                Some(detail),
            )
            .await
        }
    }
    let mut restart_required = Vec::new();
    if old.server.data_dir != new.server.data_dir {
        restart_required.push("data_dir".to_string());
    }
    if old.server.admin_addr != new.server.admin_addr {
        restart_required.push("admin_addr".to_string());
    }
    if old.server.admin_token_file != new.server.admin_token_file {
        restart_required.push("admin_token_file".to_string());
    }
    if old.telegram.admin_chat_id != new.telegram.admin_chat_id {
        restart_required.push("admin_chat_id".to_string());
    }
    if old.telegram.api_base != new.telegram.api_base {
        restart_required.push("api_base".to_string());
    }
    if old.staff.token_env != new.staff.token_env || old.staff.token_file != new.staff.token_file {
        restart_required.push("staff_token".to_string());
    }
    if old.staff.api_base != new.staff.api_base {
        restart_required.push("staff_api_base".to_string());
    }
    let new_token = std::fs::read_to_string(&new.server.admin_token_file)
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    if new_token.as_deref() != token {
        restart_required.push("admin_token".to_string());
    }
    // A reload rereads the staff allowlist too: members added or removed take effect without a restart, and each
    // member's scoped command menu is pushed again.
    let staff_members = staff.map(|_| new.resolved_staff_members(env));
    let intake_changed = old.intake != new.intake;
    if let Ok(mut stored) = config_cell.lock() {
        *stored = new.clone();
    }
    if let (Some(staff), Some(members)) = (staff, staff_members) {
        staff.replace_members(members);
        crate::staff::engine::push_scoped_commands(pool, staff).await;
    }
    // An intake change restarts the worker in place, so turning intake on or off no longer needs a service restart.
    if intake_changed {
        if let Some(staff) = staff {
            staff.restart_intake(&new).await;
        }
    }
    let version = crate::mm::autonomy_repo::AutonomyRepo::load_policy(pool)
        .await
        .map(|policy| policy.version)
        .unwrap_or(0);
    Ok(ReloadOutcome { policy_version: version, restart_required })
}

async fn handle(health: Health, request: Request<Body>) -> Result<Response<Body>, hyper::Error> {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let query = request.uri().query().unwrap_or("").to_string();
    let response = if path == "/healthz" && method == Method::GET {
        let reasons = unhealthy_reasons(&health).await;
        if reasons.is_empty() {
            text_response(StatusCode::OK, "ok\n".into(), "text/plain")
        } else {
            text_response(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("unhealthy: {}\n", reasons.join(",")),
                "text/plain",
            )
        }
    } else if path == "/metrics" && method == Method::GET {
        let text = metrics::render(&health.pool).await;
        text_response(StatusCode::OK, metrics_text(&health, text), "text/plain; version=0.0.4")
    } else if path.starts_with("/v1/") {
        admin(&health, request, &path, &query).await
    } else {
        text_response(StatusCode::NOT_FOUND, "not found\n".into(), "text/plain")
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
    let config_path = config::load(options.config.as_deref(), &env).path;
    if let Err(error) = config.level() {
        eprintln!("matchwise daemon: {error}");
        return 78;
    }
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

    // Merge the bot-written overrides on top of the file before anything reads the configuration. A reload does the
    // same, so what the bot saved survives a restart and a reload.
    crate::telegram::match_chat::configure(config.introductions.chat_window_hours);
    let config = match super::overrides::effective(&config, &pool).await {
        Ok(config) => config,
        Err(error) => {
            eprintln!("matchwise daemon: could not read settings overrides: {error}");
            let _ = manager.cleanup().await;
            return 78;
        }
    };
    let stored_key = crate::ai::settings::resolve_key(&pool).await.ok().flatten().is_some();
    let errors: Vec<String> = config
        .validate_with_key(&env, stored_key)
        .into_iter()
        .filter(|issue| issue.is_error())
        .map(|issue| issue.message)
        .collect();
    if !errors.is_empty() {
        eprintln!("matchwise daemon: refusing to start:\n  - {}", errors.join("\n  - "));
        let _ = manager.cleanup().await;
        return 78;
    }
    let level = match config.level() {
        Ok(level) => level,
        Err(error) => {
            eprintln!("matchwise daemon: {error}");
            let _ = manager.cleanup().await;
            return 78;
        }
    };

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
    let cancel = tokio_util::sync::CancellationToken::new();

    let admin_token = std::fs::read_to_string(&config.server.admin_token_file)
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        .map(Arc::new);
    let config_cell = Arc::new(Mutex::new(config.clone()));
    let intake_runtime = Arc::new(crate::intake::worker::IntakeRuntime::default());

    let candidate_api: Arc<dyn TelegramApi> = api.clone();
    let candidate_pump = crate::telegram::status::StatusPump::spawn(
        pool.clone(),
        candidate_api.clone(),
        crate::telegram::repo::Bot::Candidate,
        cancel.clone(),
    );
    crate::telegram::candidate_jobs::spawn(pool.clone(), candidate_api.clone(), candidate_pump.clone(), cancel.clone());
    // The staff bot is enabled only when its token resolves. Its own reload handle shares the running config.
    let staff = match config.telegram_staff_token(&env) {
        Ok(Some(staff_token)) => {
            let staff_api: Arc<dyn TelegramApi> = Arc::new(HttpTelegramApi::with_base(&config.staff.api_base, &staff_token));
            let mut reload = crate::staff::ReloadContext::new(
                config_cell.clone(),
                config_path.clone(),
                admin_token.clone(),
                env.clone(),
            );
            reload.intake = intake_runtime.clone();
            let runtime = Arc::new(crate::staff::StaffRuntime::new(staff_api.clone(), config.resolved_staff_members(&env), Some(reload)));
            Some((staff_api, runtime))
        }
        _ => None,
    };

    // One status pump per bot, shared by the update loop and the intake worker so edits are paced together.
    let staff_pump = staff.as_ref().map(|(api, _)| {
        crate::telegram::status::StatusPump::spawn(
            pool.clone(),
            api.clone(),
            crate::telegram::repo::Bot::Staff,
            cancel.clone(),
        )
    });

    // Slow staff actions (AI analysis, agent runs, exports, document parsing) run in a durable job runner so one
    // slow action never freezes the update loop for every staff member.
    let staff_jobs = match (&staff, &staff_pump) {
        (Some((api, _)), Some(pump)) => Some(crate::staff::jobs::JobRunner::spawn(
            pool.clone(),
            api.clone(),
            Some(pump.clone()),
            crate::staff::jobs::JobRunnerConfig::default(),
            cancel.clone(),
        )),
        _ => None,
    };

    // Alerts go to every owner through the staff bot when it is enabled and has alerts on; otherwise to the
    // admin chat through the candidate bot.
    let (alert_api, recipients, alerts_on): (Arc<dyn TelegramApi>, Vec<i64>, bool) = match &staff {
        Some((staff_api, runtime)) => (staff_api.clone(), if config.staff.alerts { runtime.owners() } else { Vec::new() }, config.staff.alerts),
        None => (candidate_api.clone(), vec![config.telegram.admin_chat_id], config.telegram.alerts),
    };
    let alerter = Arc::new(crate::telegram::alerts::Alerter::new(
        pool.clone(),
        alert_api,
        recipients,
        alerts_on,
        Duration::from_secs(3600),
    ));

    // Let a bot save or reload restart the intake worker in place. The builder captures the same pool, store, staff
    // API and alerter the boot path uses.
    if let Some((_, runtime)) = &staff {
        let builder_pool = pool.clone();
        let builder_store = crate::mm::photo_repo::PhotoStore::new(photos.clone());
        let builder_api: Option<Arc<dyn TelegramApi>> = staff.as_ref().map(|(api, _)| api.clone());
        let builder_alerter = alerter.clone();
        let builder_pump = staff_pump.clone();
        runtime.set_intake_deps(Arc::new(move |config: &RuntimeConfig| {
            Arc::new(crate::intake::worker::WorkerDeps {
                pool: builder_pool.clone(),
                store: builder_store.clone(),
                staff_api: builder_api.clone(),
                alerter: builder_alerter.clone(),
                config: crate::intake::worker::IntakeWorkerConfig {
                    concurrency: config.intake.concurrency,
                    model_calls_per_day: config.intake.model_calls_per_day,
                    max_attempts: config.intake.max_attempts,
                    quiet_secs: config.intake.quiet_secs,
                    ..Default::default()
                },
                status: builder_pump.clone(),
            })
        }));
    }

    // With the staff bot on, the candidate bot's admin intercept is disabled (admin_chat_id = 0).
    let candidate_admin = if staff.is_some() { 0 } else { config.telegram.admin_chat_id };
    let supervisor = Supervisor::spawn(
        pool.clone(),
        candidate_api.clone(),
        photos.clone(),
        SupervisorConfig::new(candidate_admin, false).with_status(candidate_pump.clone()),
        alerter.clone(),
    );
    let telegram = supervisor.runtime();

    let mut staff_supervisor = None;
    if let Some((staff_api, runtime)) = &staff {
        crate::staff::engine::push_scoped_commands(&pool, runtime).await;
        let sup = Supervisor::spawn(
            pool.clone(),
            staff_api.clone(),
            photos.clone(),
            SupervisorConfig::new(0, false)
                .with_staff(runtime.clone())
                .with_jobs(staff_jobs.clone().expect("the job runner exists when the staff bot does"))
                .with_status(staff_pump.clone().expect("the staff pump exists when the staff bot does")),
            alerter.clone(),
        );
        staff_supervisor = Some(sup);

        // Delete expired reveal messages now (a restart must not leave one on screen) and every minute after.
        let sweep_pool = pool.clone();
        let sweep_api = staff_api.clone();
        let sweep_cancel = cancel.clone();
        let _ = crate::staff::ephemeral::sweep(&sweep_pool, sweep_api.as_ref()).await;
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            loop {
                tokio::select! {
                    _ = sweep_cancel.cancelled() => break,
                    _ = tick.tick() => {}
                }
                let _ = crate::staff::ephemeral::sweep(&sweep_pool, sweep_api.as_ref()).await;
            }
        });

        // Push inbox events to every current staff member every five seconds. The text carries only a kind label,
        // a short profile reference and an Open button; message text never leaves the thread.
        let push_pool = pool.clone();
        let push_runtime = runtime.clone();
        let push_cancel = cancel.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(5));
            loop {
                tokio::select! {
                    _ = push_cancel.cancelled() => break,
                    _ = tick.tick() => {}
                }
                let _ = crate::staff::inbox::push_pending(&push_pool, push_runtime.as_ref()).await;
            }
        });
    }

    // Autonomous intake runs next to the agent when enabled. It shares the staff bot's API for forwarded photos
    // and receipts; the export backlog needs no bot at all.
    if config.intake.enabled {
        let staff_api: Option<Arc<dyn TelegramApi>> = staff.as_ref().map(|(api, _)| api.clone());
        let deps = Arc::new(crate::intake::worker::WorkerDeps {
            pool: pool.clone(),
            store: crate::mm::photo_repo::PhotoStore::new(photos.clone()),
            staff_api,
            alerter: alerter.clone(),
            config: crate::intake::worker::IntakeWorkerConfig {
                concurrency: config.intake.concurrency,
                model_calls_per_day: config.intake.model_calls_per_day,
                max_attempts: config.intake.max_attempts,
                ..Default::default()
            },
            status: staff_pump.clone(),
        });
        intake_runtime.start(deps).await;
    }

    let monitor_pool = pool.clone();
    let monitor_cancel = cancel.clone();
    tokio::spawn(async move {
        super::monitor::run_loop(monitor_pool, alerter, monitor_cancel).await;
    });
    let health = Health {
        pool: pool.clone(),
        agent: agent.clone(),
        telegram: telegram.clone(),
        staff: staff_supervisor.as_ref().map(|s| s.runtime()),
        staff_dir: staff.as_ref().map(|(_, runtime)| runtime.clone()),
        workers: true,
        config: config_cell,
        config_path,
        token: admin_token,
    };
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
            cancel.cancel();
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
    if let Some(staff) = &staff_supervisor {
        staff.stop().await;
    }
    intake_runtime.stop().await;
    agent.stop().await;
    let _ = manager.cleanup().await;
    log::info!("matchwise daemon stopped");
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::repository::ORG;

    async fn test_health(token: Option<&str>, config_path: Option<std::path::PathBuf>) -> Health {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        Health {
            pool,
            agent: Arc::new(AgentRuntime::default()),
            telegram: Arc::new(TelegramRuntime::default()),
            staff: None,
            staff_dir: None,
            workers: false,
            config: Arc::new(Mutex::new(RuntimeConfig::default())),
            config_path,
            token: token.map(|token| Arc::new(token.to_string())),
        }
    }

    fn request(method: Method, path: &str, token: Option<&str>, body: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(token) = token {
            builder = builder.header(hyper::header::AUTHORIZATION, format!("Bearer {token}"));
        }
        builder
            .body(body.map(|text| Body::from(text.to_string())).unwrap_or_else(Body::empty))
            .unwrap()
    }

    async fn json_body(response: Response<Body>) -> serde_json::Value {
        let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn token_comparison_is_exact() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"", b"x"));
    }

    #[tokio::test]
    async fn health_and_metrics_need_no_token() {
        let health = test_health(None, None).await;
        let response = handle(health.clone(), request(Method::GET, "/healthz", None, None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = handle(health, request(Method::GET, "/metrics", None, None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.contains("matchwise_queue_depth"));
    }

    #[tokio::test]
    async fn admin_api_requires_a_token_and_is_disabled_without_one() {
        let disabled = test_health(None, None).await;
        let response = handle(disabled, request(Method::GET, "/v1/status", Some("x"), None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(json_body(response).await["error"], "admin_api_disabled");

        let health = test_health(Some("secret"), None).await;
        let response = handle(health.clone(), request(Method::GET, "/v1/status", None, None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = handle(health.clone(), request(Method::GET, "/v1/status", Some("wrong"), None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = handle(health, request(Method::GET, "/v1/status", Some("secret"), None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn pause_status_resume_round_trip_is_audited_as_operator() {
        let health = test_health(Some("secret"), None).await;
        let response = handle(
            health.clone(),
            request(Method::POST, "/v1/pause", Some("secret"), Some(r#"{"reason":"maintenance"}"#)),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = handle(health.clone(), request(Method::GET, "/v1/status", Some("secret"), None)).await.unwrap();
        let status = json_body(response).await;
        assert_eq!(status["paused"], true);
        assert_eq!(status["pause"]["by"], "operator");
        let response = handle(health.clone(), request(Method::POST, "/v1/resume", Some("secret"), None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let detail: Option<String> = sqlx::query_scalar("SELECT detail FROM mm_audit_log WHERE action='agent_paused' ORDER BY id DESC LIMIT 1")
            .fetch_one(&health.pool)
            .await
            .unwrap();
        assert_eq!(detail.as_deref(), Some("admin_api:maintenance"));
        let actor: String = sqlx::query_scalar("SELECT actor FROM mm_audit_log WHERE action='agent_resumed' ORDER BY id DESC LIMIT 1")
            .fetch_one(&health.pool)
            .await
            .unwrap();
        assert_eq!(actor, "operator");
    }

    #[tokio::test]
    async fn reload_rejects_an_invalid_file_and_keeps_the_policy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("matchwise.toml");
        std::fs::write(&path, "[server]\ndata_dirs = \"/x\"\n").unwrap();
        let health = test_health(Some("secret"), Some(path)).await;
        let response = handle(health.clone(), request(Method::POST, "/v1/reload", Some("secret"), None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let version: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_agent_policy WHERE org_id=?")
            .bind(ORG)
            .fetch_one(&health.pool)
            .await
            .unwrap();
        assert_eq!(version, 0);
    }

    #[tokio::test]
    async fn reload_with_a_changed_budget_bumps_the_version_and_reports_restart_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("matchwise.toml");
        std::fs::write(
            &path,
            r#"
[server]
admin_addr = "127.0.0.1:9999"

[ai]
provider = "none"
base_url = "http://127.0.0.1:1"

[telegram]
alerts = false

[autonomy]
model_calls_per_hour = 77
model_calls_per_day = 100
"#,
        )
        .unwrap();
        let health = test_health(Some("secret"), Some(path)).await;
        let response = handle(health.clone(), request(Method::POST, "/v1/reload", Some("secret"), None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(body["policy_version"], 1);
        assert!(body["restart_required"].as_array().unwrap().iter().any(|field| field == "admin_addr"));
        let policy = crate::mm::autonomy_repo::AutonomyRepo::load_policy(&health.pool).await.unwrap();
        assert_eq!(policy.budgets.model_calls_per_hour, 77);
    }

    #[tokio::test]
    async fn runs_carry_no_profile_id_and_veto_marks_scheduled_steps() {
        let health = test_health(Some("secret"), None).await;
        crate::mm::repository::MmRepository::insert_profile_with_status(&health.pool, &matchmaking_core::Profile::new("p1"), "active")
            .await
            .unwrap();
        let run_id = crate::agent::repo::start(&health.pool, "p1", None, Some("scan")).await.unwrap();
        sqlx::query("INSERT INTO mm_agent_steps (run_id, turn, action, status, observation, actor, created_at, scheduled_at, due_at) VALUES (?,0,'{\"tool\":\"finish\",\"args\":{}}','scheduled','{}','agent:1',?,?,?)")
            .bind(run_id)
            .bind(chrono::Utc::now().to_rfc3339())
            .bind(chrono::Utc::now().timestamp())
            .bind(chrono::Utc::now().timestamp())
            .execute(&health.pool)
            .await
            .unwrap();
        let response = handle(health.clone(), request(Method::GET, "/v1/runs", Some("secret"), None)).await.unwrap();
        let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(!text.contains("profile_id"), "{text}");
        let response = handle(
            health.clone(),
            request(Method::POST, &format!("/v1/veto/{run_id}"), Some("secret"), None),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let status: String = sqlx::query_scalar("SELECT status FROM mm_agent_steps WHERE run_id=?")
            .bind(run_id)
            .fetch_one(&health.pool)
            .await
            .unwrap();
        assert_eq!(status, "vetoed");
    }
}
