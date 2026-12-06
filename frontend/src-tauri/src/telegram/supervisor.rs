//! Keeps the bot alive without anyone pressing Start: `stopped → starting → running → backoff → fatal`.
//!
//! Any exit of the poll or outbox worker leads back to `starting` after an exponential backoff (1 s up to 60 s,
//! reset once a run has stayed up for a minute). A rejected token is `fatal`: retrying a revoked token only
//! hammers Telegram, so the supervisor alerts once and waits for the process to be restarted with a new one.
//! A 409 (another poller) is handled inside the poll loop with a 30 s pause.
//!
//! Operator alerts go to the admin chat directly, deduplicated per key to one an hour (stored in `mm_meta`, so a
//! restart does not repeat them). Alert text carries counts and fixed words only.

use super::api::{TelegramApi, TgError};
use super::repo;
use super::worker::{SupState, TelegramRuntime};
use crate::mm::autonomy_repo::AutonomyRepo;
use chrono::{DateTime, Timelike, Utc};
use sqlx::SqlitePool;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    pub backoff_initial: Duration,
    pub backoff_max: Duration,
    /// A run that stayed up this long counts as healthy and resets the backoff.
    pub healthy_after: Duration,
    pub watch_interval: Duration,
    pub check_interval: Duration,
    pub alert_dedup: Duration,
    pub admin_chat_id: i64,
    pub alerts: bool,
}

impl SupervisorConfig {
    pub fn new(admin_chat_id: i64, alerts: bool) -> Self {
        Self {
            backoff_initial: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            healthy_after: Duration::from_secs(60),
            watch_interval: Duration::from_secs(1),
            check_interval: Duration::from_secs(30),
            alert_dedup: Duration::from_secs(3600),
            admin_chat_id,
            alerts,
        }
    }
}

pub fn next_backoff(current: Duration, max: Duration) -> Duration {
    (current * 2).min(max)
}

pub struct Supervisor {
    runtime: Arc<TelegramRuntime>,
    cancel: CancellationToken,
    task: tokio::sync::Mutex<Option<JoinHandle<()>>>,
}

impl Supervisor {
    pub fn spawn(pool: SqlitePool, api: Arc<dyn TelegramApi>, photos: PathBuf, config: SupervisorConfig) -> Self {
        let runtime = Arc::new(TelegramRuntime::default());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(supervise(pool, api, photos, config, runtime.clone(), cancel.clone()));
        Self { runtime, cancel, task: tokio::sync::Mutex::new(Some(task)) }
    }

    pub fn runtime(&self) -> Arc<TelegramRuntime> {
        self.runtime.clone()
    }

    pub fn state(&self) -> SupState {
        self.runtime.sup_state()
    }

    pub async fn stop(&self) {
        self.cancel.cancel();
        if let Some(task) = self.task.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
        }
        self.runtime.stop().await;
        self.runtime.set_sup_state(SupState::Stopped);
    }
}

async fn sleep_or_cancel(cancel: &CancellationToken, d: Duration) -> bool {
    tokio::select! { _ = cancel.cancelled() => true, _ = tokio::time::sleep(d) => false }
}

struct Alerter {
    pool: SqlitePool,
    api: Arc<dyn TelegramApi>,
    chat: i64,
    enabled: bool,
    dedup: Duration,
}

impl Alerter {
    /// Send `text` unless the same key was sent within the dedup window. The key is recorded before sending, so a
    /// crash between the two loses one alert rather than repeating it.
    async fn alert(&self, key: &str, text: &str) -> bool {
        if !self.enabled || self.chat == 0 {
            return false;
        }
        let meta = format!("alert_at:{key}");
        if let Ok(Some(at)) = repo::get_meta(&self.pool, &meta).await {
            if let Ok(at) = DateTime::parse_from_rfc3339(&at) {
                if (Utc::now() - at.with_timezone(&Utc)).to_std().map(|age| age < self.dedup).unwrap_or(true) {
                    return false;
                }
            }
        }
        let _ = repo::set_meta(&self.pool, &meta, &repo::now_str()).await;
        match self.api.send_message(self.chat, &format!("Matchwise alert: {text}"), None).await {
            Ok(_) => true,
            Err(error) => {
                log::warn!("could not deliver an operator alert: {error}");
                false
            }
        }
    }
}

async fn supervise(pool: SqlitePool, api: Arc<dyn TelegramApi>, photos: PathBuf, config: SupervisorConfig, runtime: Arc<TelegramRuntime>, cancel: CancellationToken) {
    let alerter = Alerter { pool: pool.clone(), api: api.clone(), chat: config.admin_chat_id, enabled: config.alerts, dedup: config.alert_dedup };
    let mut backoff = config.backoff_initial;
    let mut seen = Seen::default();
    loop {
        runtime.set_sup_state(SupState::Starting);
        match runtime.start_with(pool.clone(), api.clone(), photos.clone(), config.admin_chat_id).await {
            Ok(bot) => {
                log::info!("telegram bot @{} running", bot.username);
                runtime.set_sup_state(SupState::Running);
                let started = tokio::time::Instant::now();
                let outcome = watch(&pool, &runtime, &alerter, &config, &cancel, &mut seen).await;
                if outcome == Watch::Cancelled {
                    return;
                }
                if started.elapsed() >= config.healthy_after {
                    backoff = config.backoff_initial;
                }
                if runtime.status().fatal_auth {
                    fatal(&runtime, &alerter, &cancel).await;
                    return;
                }
                log::warn!("telegram worker exited; restarting in {backoff:?}");
            }
            Err(TgError::Unauthorized) => {
                fatal(&runtime, &alerter, &cancel).await;
                return;
            }
            Err(error) => log::warn!("telegram did not start: {error}; retrying in {backoff:?}"),
        }
        runtime.set_sup_state(SupState::Backoff);
        if sleep_or_cancel(&cancel, backoff).await {
            return;
        }
        backoff = next_backoff(backoff, config.backoff_max);
    }
}

async fn fatal(runtime: &TelegramRuntime, alerter: &Alerter, cancel: &CancellationToken) {
    runtime.stop().await;
    runtime.set_sup_state(SupState::Fatal);
    log::error!("telegram rejected the bot token; the bot stays down until the token is replaced");
    alerter.alert("invalid_token", "Telegram rejected the bot token. The bot is down until the token is replaced and the service restarted.").await;
    cancel.cancelled().await;
}

#[derive(PartialEq, Eq)]
enum Watch {
    WorkerExited,
    Cancelled,
}

#[derive(Default)]
struct Seen {
    blocked: u64,
    rate_limited: u64,
    conflicts: u64,
    paused: Option<bool>,
}

async fn watch(pool: &SqlitePool, runtime: &TelegramRuntime, alerter: &Alerter, config: &SupervisorConfig, cancel: &CancellationToken, seen: &mut Seen) -> Watch {
    let mut last_check = tokio::time::Instant::now() - config.check_interval;
    loop {
        if sleep_or_cancel(cancel, config.watch_interval).await {
            return Watch::Cancelled;
        }
        if !runtime.status().running {
            return Watch::WorkerExited;
        }
        if last_check.elapsed() >= config.check_interval {
            last_check = tokio::time::Instant::now();
            checks(pool, runtime, alerter, seen).await;
        }
    }
}

async fn checks(pool: &SqlitePool, runtime: &TelegramRuntime, alerter: &Alerter, seen: &mut Seen) {
    let status = runtime.status();
    if status.blocked_users > seen.blocked {
        let n = status.blocked_users - seen.blocked;
        seen.blocked = status.blocked_users;
        alerter.alert("blocked_bot", &format!("{n} candidate(s) blocked the bot; messaging them has stopped.")).await;
    }
    if status.rate_limited > seen.rate_limited {
        seen.rate_limited = status.rate_limited;
        alerter.alert("telegram_rate_limited", "Telegram is rate limiting the bot; sending is backing off.").await;
    }
    if status.conflicts > seen.conflicts {
        seen.conflicts = status.conflicts;
        alerter.alert("polling_conflict", "Another process is polling this bot token. Polling is paused for 30 seconds at a time.").await;
    }
    if let Ok(policy) = AutonomyRepo::load_policy(pool).await {
        if seen.paused == Some(false) && policy.paused {
            alerter.alert("paused", "The agent is paused; no model calls will start.").await;
        }
        seen.paused = Some(policy.paused);
    }
    if let Ok(gate) = crate::mm::autonomy::ai_gate(pool).await {
        if gate != matchmaking_core::autonomy::AiGate::Open {
            alerter.alert("gate_closed", "The AI gate is closed (consent or key missing); the agent cannot run.").await;
        }
    }
    let recent: Vec<String> = sqlx::query_scalar("SELECT status FROM mm_agent_runs WHERE status != 'running' ORDER BY id DESC LIMIT 5").fetch_all(pool).await.unwrap_or_default();
    if recent.len() == 5 && recent.iter().all(|s| s == "failed") {
        alerter.alert("model_failure_streak", "The last 5 agent runs all failed.").await;
    }
    let now = Utc::now();
    let today = now.format("%Y-%m-%d").to_string();
    if now.hour() >= 9 && repo::get_meta(pool, "digest_day").await.ok().flatten().as_deref() != Some(today.as_str()) {
        let _ = repo::set_meta(pool, "digest_day", &today).await;
        if let Ok(text) = super::admin::digest_text(pool).await {
            alerter.alert(&format!("digest:{today}"), &text).await;
        }
    }
}
