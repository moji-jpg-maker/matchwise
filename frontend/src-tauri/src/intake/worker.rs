//! The daemon task that turns queued bundles into active, matchable profiles.
//!
//! For each row it creates the profile and its intake note, runs Rules+AI extraction, applies everything the run
//! suggested through [`crate::mm::autonomy::settle_intake`], attaches the photos, flags a phone duplicate, sets the
//! profile active and hands it to the matching scheduler. Pause, a closed AI gate and the separate intake budget
//! all hold the queue rather than processing it rules-only.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use matchmaking_core::autonomy::Actor;
use matchmaking_core::{Locale, Profile, Value};
use sqlx::SqlitePool;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::receipt;
use super::repo::{self, QueueRow};
use super::segment::SourceKind;
use crate::agent::scheduler::{self, Trigger};
use crate::ai::commands::prepare_for;
use crate::ai::service::{self, ExtractionMode, Session};
use crate::mm::autonomy::{ai_gate, settle_intake};
use crate::mm::intake_repo::IntakeRepo;
use crate::mm::photo_repo::{self, PhotoStore};
use crate::mm::repository::MmRepository;
use crate::telegram::alerts::Alerter;
use crate::telegram::api::TelegramApi;
use crate::telegram::status::{StatusKey, StatusPump};

/// How the worker behaves. The concurrency and budget come from `[intake]`; the rest are safe defaults.
#[derive(Debug, Clone)]
pub struct IntakeWorkerConfig {
    pub concurrency: usize,
    pub model_calls_per_day: u32,
    pub max_attempts: i64,
    pub tick: Duration,
    pub quiet_secs: i64,
}

impl Default for IntakeWorkerConfig {
    fn default() -> Self {
        Self { concurrency: 2, model_calls_per_day: 5000, max_attempts: 3, tick: Duration::from_secs(5), quiet_secs: 20 }
    }
}

/// Everything the worker needs. Shared with the live collectors (which use the same staff API and store).
pub struct WorkerDeps {
    pub pool: SqlitePool,
    pub store: PhotoStore,
    /// The staff bot's API, used to download forwarded photos and edit receipts. `None` when the staff bot is off.
    pub staff_api: Option<Arc<dyn TelegramApi>>,
    pub alerter: Arc<Alerter>,
    pub config: IntakeWorkerConfig,
    /// Paces receipt and batch-summary edits. `None` falls back to direct edits (tests).
    pub status: Option<StatusPump>,
}

/// The running worker tasks.
#[derive(Default)]
pub struct IntakeRuntime {
    inner: tokio::sync::Mutex<Option<(CancellationToken, Vec<JoinHandle<()>>)>>,
}

impl IntakeRuntime {
    pub async fn start(&self, deps: Arc<WorkerDeps>) {
        let mut inner = self.inner.lock().await;
        if inner.as_ref().is_some_and(|(_, tasks)| tasks.iter().any(|t| !t.is_finished())) {
            return;
        }
        if let Some((_, tasks)) = inner.take() {
            for task in tasks {
                let _ = task.await;
            }
        }
        // A crash may have left rows mid-processing; put them back so they resume.
        let _ = repo::reset_processing(&deps.pool).await;
        let cancel = CancellationToken::new();
        let mut tasks = Vec::new();
        let concurrency = deps.config.concurrency.max(1);
        for index in 0..concurrency {
            let deps = deps.clone();
            let token = cancel.clone();
            tasks.push(tokio::spawn(worker_loop(deps, token, index == 0)));
        }
        *inner = Some((cancel, tasks));
    }

    pub async fn is_running(&self) -> bool {
        self.inner.lock().await.as_ref().is_some_and(|(_, tasks)| tasks.iter().any(|t| !t.is_finished()))
    }

    pub async fn stop(&self) {
        let mut inner = self.inner.lock().await;
        if let Some((cancel, tasks)) = inner.take() {
            cancel.cancel();
            for task in tasks {
                let _ = task.await;
            }
        }
    }
}

async fn worker_loop(deps: Arc<WorkerDeps>, token: CancellationToken, leader: bool) {
    let mut tick = tokio::time::interval(deps.config.tick);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_block: Option<Blocked> = None;
    loop {
        tokio::select! {
            biased;
            _ = token.cancelled() => break,
            _ = tick.tick() => {}
        }
        if leader {
            let now = chrono::Utc::now().timestamp();
            if let Ok(closed) = repo::close_quiet(&deps.pool, deps.config.quiet_secs, now).await {
                for id in closed {
                    if let Ok(Some(row)) = repo::get(&deps.pool, id).await {
                        let locale = receipt_locale(&deps, &row).await;
                        let position = repo::queue_position(&deps.pool, &row).await.ok();
                        let text = receipt::closed_text(locale, &row, position);
                        let keyboard = receipt::closed_keyboard(locale, &row);
                        let final_ = row.status == "orphan";
                        edit_receipt(&deps, &row, &text, keyboard.as_ref(), final_).await;
                    }
                }
            }
        }
        let blocked = block_reason(&deps).await;
        if leader && last_block != Some(blocked) {
            update_held_receipts(&deps, blocked).await;
            last_block = Some(blocked);
        }
        match blocked {
            Blocked::Ready => {}
            Blocked::Paused => {
                deps.alerter.alert("intake_paused", "intake is holding the queue: operations are paused").await;
                continue;
            }
            Blocked::StepOff => continue,
            Blocked::GateClosed => {
                deps.alerter.alert("intake_gate", "intake is holding the queue: the AI gate is closed").await;
                continue;
            }
            Blocked::Budget => {
                // One alert per UTC day, then sleep until the budget resets rather than polling.
                let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
                deps.alerter
                    .alert(&format!("intake_budget:{today}"), "intake reached its daily model-call budget and is waiting for the next UTC day")
                    .await;
                sleep_until_next_utc_day(&token).await;
                continue;
            }
        }
        let claimed = match repo::claim_next(&deps.pool).await {
            Ok(row) => row,
            Err(error) => {
                log::warn!("intake claim failed: {error}");
                continue;
            }
        };
        let Some(row) = claimed else { continue };
        match process_row(&deps, &row).await {
            Ok(()) => {}
            Err(error) => handle_failure(&deps, &row, &error).await,
        }
    }
}

/// Why the worker may not process a row right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Blocked {
    Ready,
    Paused,
    /// The autonomy level leaves `AcceptExtraction` off, so intake could never fill a profile.
    StepOff,
    GateClosed,
    Budget,
}

/// Decide whether the worker may process a row. Pause, the AI gate and the daily budget all hold the queue rather
/// than processing it rules-only.
pub(crate) async fn block_reason(deps: &WorkerDeps) -> Blocked {
    let policy = match crate::mm::autonomy_repo::AutonomyRepo::load_policy(&deps.pool).await {
        Ok(policy) => policy,
        Err(_) => return Blocked::GateClosed,
    };
    if policy.paused {
        return Blocked::Paused;
    }
    if policy.mode_of(matchmaking_core::autonomy::Step::AcceptExtraction) == matchmaking_core::autonomy::StepMode::Off {
        return Blocked::StepOff;
    }
    if !matches!(ai_gate(&deps.pool).await, Ok(matchmaking_core::autonomy::AiGate::Open)) {
        return Blocked::GateClosed;
    }
    let limit = deps.config.model_calls_per_day;
    if limit > 0 {
        if let Ok(used) = repo::calls_today(&deps.pool).await {
            if used >= i64::from(limit) {
                return Blocked::Budget;
            }
        }
    }
    Blocked::Ready
}

/// Sleep until the next UTC midnight (or until the worker is cancelled), so an exhausted budget does not poll.
async fn sleep_until_next_utc_day(token: &CancellationToken) {
    let now = chrono::Utc::now();
    let next = (now.date_naive() + chrono::Days::new(1)).and_hms_opt(0, 0, 0).map(|d| d.and_utc()).unwrap_or(now);
    let secs = (next - now).num_seconds().max(1) as u64;
    tokio::select! {
        _ = token.cancelled() => {}
        _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
    }
}

async fn process_row(deps: &WorkerDeps, row: &QueueRow) -> Result<(), String> {
    let (config, mode, backend) = prepare_for(&deps.pool, Locale::En).await?;
    process_row_with(deps, row, &config, mode, backend.as_ref()).await
}

/// [`process_row`] with the model given, so a test can drive the whole path with a scripted backend.
pub(crate) async fn process_row_with(
    deps: &WorkerDeps,
    row: &QueueRow,
    config: &crate::ai::settings::AiConfig,
    mode: crate::ai::settings::Mode,
    backend: &dyn crate::ai::backend::LlmBackend,
) -> Result<(), String> {
    let pool = &deps.pool;
    let batch_id = format!("intake:{}", row.id);
    let profile_id = match &row.profile_id {
        Some(id) => id.clone(),
        None => {
            let reg = MmRepository::registry(pool).await.map_err(|e| e.to_string())?;
            let profile = Profile::new(uuid::Uuid::new_v4().to_string());
            let issues = profile.validate(&reg);
            if !issues.is_empty() {
                return Err(format!("the new profile is invalid ({} issues)", issues.len()));
            }
            IntakeRepo::insert_profile_with_note(pool, &profile, &batch_id, &row.text, "Intake")
                .await
                .map_err(|e| e.to_string())?;
            repo::set_profile(pool, row.id, &profile.id).await?;
            profile.id
        }
    };

    // Rules + AI over every eligible field, preferences on, as the system actor.
    let session = Session { backend, provider: config.provider.clone(), model: config.model.clone(), mode, locale: Locale::En, agent_config: None };
    let view = service::extract_profile_in_mode(pool, Some(&session), ExtractionMode::RulesAi, &profile_id, None, None, true, Actor::System, &|_| {}).await?;
    settle_intake(pool, &profile_id, view.run_id).await?;

    let saved_photos = attach_photos(deps, row, &profile_id).await?;
    let duplicate = flag_duplicates(pool, &profile_id).await?;

    // The profile is created active; hand it to the matching scheduler.
    scheduler::enqueue(pool, &profile_id, Trigger::IntakeBatch).await?;
    repo::mark_done(pool, row.id, &profile_id).await?;

    if let Some(stored) = MmRepository::get_profile(pool, &profile_id).await.map_err(|e| e.to_string())? {
        let name = match stored.profile.get("full_name") {
            Some(Value::Text(text)) => text.clone(),
            _ => String::new(),
        };
        let locale = receipt_locale(deps, row).await;
        let (mut text, keyboard) = receipt::created_text(
            locale,
            &profile_id,
            &name,
            stored.profile.fields.len(),
            row.photos.len(),
            saved_photos,
            duplicate,
        );
        if matchmaking_core::gender_of(&stored.profile).is_none() {
            text.push_str(locale.pick("\n⚠ Gender unknown — matching is unavailable until it is set.", "\n⚠ جنسیت نامشخص — تا تعیین آن تطبیق داده نمی‌شود"));
        }
        edit_receipt(deps, row, &text, Some(&keyboard), true).await;
    }
    Ok(())
}

/// Attach the row's photos and return how many were actually stored this time.
async fn attach_photos(deps: &WorkerDeps, row: &QueueRow, profile_id: &str) -> Result<usize, String> {
    match SourceKind::parse(&row.source_kind) {
        Some(SourceKind::Export) => {
            let paths: Vec<PathBuf> = row.photos.iter().map(PathBuf::from).collect();
            let outcome = photo_repo::add_paths(&deps.pool, &deps.store, profile_id, &paths).await?;
            Ok(outcome.photos.len())
        }
        _ => {
            let Some(api) = &deps.staff_api else {
                return if row.photos.is_empty() { Ok(0) } else { Err("no staff bot is available to download the photos".into()) };
            };
            let mut items: Vec<(String, Vec<u8>)> = Vec::new();
            for (index, file_id) in row.photos.iter().enumerate() {
                match download_photo(api.as_ref(), file_id).await {
                    Ok(bytes) => items.push((format!("intake-{index}.jpg"), bytes)),
                    Err(error) => log::warn!("an intake photo could not be downloaded: {error}"),
                }
            }
            let outcome = photo_repo::add_bytes(&deps.pool, &deps.store, profile_id, &items).await?;
            Ok(outcome.photos.len())
        }
    }
}

async fn download_photo(api: &dyn TelegramApi, file_id: &str) -> Result<Vec<u8>, String> {
    let info = api.get_file(file_id).await.map_err(|e| e.to_string())?;
    api.download_file(&info).await.map_err(|e| e.to_string())
}

/// Flag a phone number that already belongs to another active profile. Both stay active.
async fn flag_duplicates(pool: &SqlitePool, profile_id: &str) -> Result<bool, String> {
    repo::flag_phone_duplicate(pool, profile_id).await
}

pub(crate) async fn handle_failure(deps: &WorkerDeps, row: &QueueRow, error: &str) {
    log::warn!("intake row {} failed: {error}", row.id);
    let locale = receipt_locale(deps, row).await;
    let final_attempt = row.attempts >= deps.config.max_attempts;
    let text = receipt::failed_text(locale, crate::staff::render::Failure::classify(error), final_attempt);
    if final_attempt {
        let _ = repo::mark_failed(&deps.pool, row.id, error).await;
        edit_receipt(deps, row, &text, None, true).await;
    } else {
        let _ = repo::requeue(&deps.pool, row.id, error).await;
        edit_receipt(deps, row, &text, None, false).await;
    }
}

/// The staff chat's language, or Persian when the row has no staff chat (a channel post).
async fn receipt_locale(deps: &WorkerDeps, row: &QueueRow) -> Locale {
    match row.chat_id {
        Some(chat_id) => crate::staff::state::locale(&deps.pool, chat_id).await.unwrap_or(Locale::Fa),
        None => Locale::Fa,
    }
}

/// Edit every open receipt and batch summary once when the queue starts or stops being held, so nobody is left
/// looking at "Queued" while nothing is moving.
async fn update_held_receipts(deps: &WorkerDeps, blocked: Blocked) {
    let Ok(rows) = repo::open_receipts(&deps.pool).await else { return };
    let mut seen = std::collections::HashSet::new();
    for row in rows {
        if let Some(message_id) = row.receipt_message_id {
            if !seen.insert(message_id) {
                continue;
            }
        }
        let locale = receipt_locale(deps, &row).await;
        match blocked {
            Blocked::Ready => {
                let text = if row.status == "collecting" {
                    receipt::collecting_text(locale, row.photos.len(), !row.text.trim().is_empty())
                } else {
                    let position = repo::queue_position(&deps.pool, &row).await.ok();
                    receipt::queued_text(locale, position)
                };
                edit_receipt(deps, &row, &text, None, false).await;
            }
            Blocked::Paused | Blocked::GateClosed | Blocked::Budget | Blocked::StepOff => {
                let reason = match blocked {
                    Blocked::Paused => "paused",
                    Blocked::Budget => "budget",
                    _ => "gate",
                };
                let text = receipt::held_text(locale, reason);
                edit_receipt(deps, &row, &text, None, false).await;
            }
        }
    }
}

async fn edit_receipt(
    deps: &WorkerDeps,
    row: &QueueRow,
    text: &str,
    keyboard: Option<&crate::telegram::types::Keyboard>,
    final_: bool,
) {
    let (Some(_api), Some(chat_id), Some(message_id)) = (deps.staff_api.as_ref(), row.chat_id, row.receipt_message_id) else {
        return;
    };
    // A document batch shares one summary message. Recompute the whole batch's counts rather than showing this
    // row's own Created or Failed text, so the summary always reflects every entry in the file.
    if row.source_kind == SourceKind::Document.as_str() {
        let Some(prefix) = row.source_key.rsplit_once(':').map(|(head, _)| format!("{head}:")) else {
            return;
        };
        let Ok(counts) = repo::batch_counts(&deps.pool, &prefix).await else { return };
        let locale = crate::staff::state::locale(&deps.pool, chat_id).await.unwrap_or(Locale::Fa);
        let held = matches!(block_reason(deps).await, Blocked::Paused | Blocked::GateClosed | Blocked::Budget);
        let summary = receipt::batch_text(locale, receipt::BatchView::Counts(&counts), held);
        let handles = crate::staff::batch::batch_handles(&deps.pool, chat_id, &prefix, &counts).await;
        let keyboard = receipt::batch_keyboard(locale, &handles);
        let final_ = counts.total_open() == 0;
        deliver_status(deps, StatusKey::Batch(prefix), chat_id, message_id, summary, keyboard, final_).await;
        return;
    }
    deliver_status(deps, StatusKey::Receipt(row.id), chat_id, message_id, text.to_string(), keyboard.cloned(), final_).await;
}

/// Hand a status update to the pump when one is attached, or edit directly in tests. A missing message id means the
/// receipt has not been sent yet; the pump can send it, a direct edit cannot.
async fn deliver_status(
    deps: &WorkerDeps,
    key: StatusKey,
    chat_id: i64,
    message_id: i64,
    text: String,
    keyboard: Option<crate::telegram::types::Keyboard>,
    final_: bool,
) {
    if let Some(pump) = &deps.status {
        pump.set(key, chat_id, Some(message_id), text, keyboard, final_);
        return;
    }
    let Some(api) = deps.staff_api.as_ref() else { return };
    receipt::edit(api.as_ref(), chat_id, message_id, &text, keyboard.as_ref()).await;
}
