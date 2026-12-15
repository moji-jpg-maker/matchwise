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
use super::alerts::Alerter;
use super::repo::Bot;
use super::status::StatusPump;
use super::worker::{SupState, TelegramRuntime};
use sqlx::SqlitePool;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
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
    /// Which bot this supervisor runs. The candidate bot by default.
    pub bot: Bot,
    /// Present only for the staff bot.
    pub staff: Option<Arc<crate::staff::StaffRuntime>>,
    /// Present only for the staff bot: the durable job runner.
    pub jobs: Option<Arc<crate::staff::jobs::JobRunner>>,
    /// Paces in-place status edits for this bot.
    pub status: Option<StatusPump>,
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
            bot: Bot::Candidate,
            staff: None,
            jobs: None,
            status: None,
        }
    }

    pub fn for_bot(mut self, bot: Bot) -> Self {
        self.bot = bot;
        self
    }

    pub fn with_staff(mut self, staff: Arc<crate::staff::StaffRuntime>) -> Self {
        self.bot = Bot::Staff;
        self.staff = Some(staff);
        self
    }

    pub fn with_status(mut self, status: StatusPump) -> Self {
        self.status = Some(status);
        self
    }

    pub fn with_jobs(mut self, jobs: Arc<crate::staff::jobs::JobRunner>) -> Self {
        self.jobs = Some(jobs);
        self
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
    /// Spawn with a shared alerter, so the supervisor's own checks and the monitor deliver to the same recipients.
    pub fn spawn(pool: SqlitePool, api: Arc<dyn TelegramApi>, photos: PathBuf, config: SupervisorConfig, alerter: Arc<Alerter>) -> Self {
        let runtime = match &config.staff {
            Some(staff) => TelegramRuntime::staff(staff.clone()),
            None => TelegramRuntime::for_bot(config.bot),
        };
        let runtime = match &config.status {
            Some(status) => runtime.with_pump(status.clone()),
            None => runtime,
        };
        let runtime = match &config.jobs {
            Some(jobs) => runtime.with_jobs(jobs.clone()),
            None => runtime,
        };
        let runtime = Arc::new(runtime);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(supervise(pool, api, photos, config, runtime.clone(), cancel.clone(), alerter));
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

async fn supervise(pool: SqlitePool, api: Arc<dyn TelegramApi>, photos: PathBuf, config: SupervisorConfig, runtime: Arc<TelegramRuntime>, cancel: CancellationToken, alerter: Arc<Alerter>) {
    let mut backoff = config.backoff_initial;
    let mut seen = Seen::default();
    loop {
        runtime.set_sup_state(SupState::Starting);
        match runtime.start_with(pool.clone(), api.clone(), photos.clone(), config.admin_chat_id).await {
            Ok(bot) => {
                log::info!("telegram {} bot @{} running", config.bot.as_str(), bot.username);
                runtime.set_sup_state(SupState::Running);
                let started = tokio::time::Instant::now();
                let outcome = watch(&pool, &runtime, alerter.as_ref(), &config, &cancel, &mut seen).await;
                if outcome == Watch::Cancelled {
                    return;
                }
                if started.elapsed() >= config.healthy_after {
                    backoff = config.backoff_initial;
                }
                if runtime.status().fatal_auth {
                    fatal(&runtime, alerter.as_ref(), &cancel).await;
                    return;
                }
                log::warn!("telegram worker exited; restarting in {backoff:?}");
            }
            Err(TgError::Unauthorized) => {
                fatal(&runtime, alerter.as_ref(), &cancel).await;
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

async fn checks(_pool: &SqlitePool, runtime: &TelegramRuntime, alerter: &Alerter, seen: &mut Seen) {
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
}
