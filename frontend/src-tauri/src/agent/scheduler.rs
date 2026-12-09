//! Desktop-only background agent. Work is ordered by its durable queue id;
//! concurrent events coalesce per profile. Every subject uses the existing
//! runtime, policy checks, redaction, tools and run audit.
use super::{ensure_open, run_subject_cancellable, runtime_lock};
use crate::ai::{commands::prepare_for, service::Session};
use crate::mm::{autonomy_repo::AutonomyRepo, repository::ORG};
use matchmaking_core::{
    autonomy::{Step, StepMode},
    Locale,
};
use sqlx::{Row, SqlitePool};
use std::time::Duration;
use tokio::{sync::Mutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;

pub(crate) const TICK: Duration = Duration::from_secs(1);
const SCAN_INTERVAL: Duration = Duration::from_secs(15 * 60);

struct Running {
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

#[derive(Default)]
pub struct AgentRuntime {
    running: Mutex<Option<Running>>,
}

impl AgentRuntime {
    pub async fn start(&self, pool: SqlitePool) {
        let mut running = self.running.lock().await;
        if running
            .as_ref()
            .is_some_and(|worker| !worker.task.is_finished())
        {
            return;
        }
        if let Some(previous) = running.take() {
            let _ = previous.task.await;
        }
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let task = tokio::spawn(worker(
            pool,
            token,
            TICK,
            SCAN_INTERVAL,
            |pool, token| async move { tick_once(&pool, &token).await },
        ));
        *running = Some(Running { cancel, task });
    }

    pub async fn is_running(&self) -> bool {
        self.running
            .lock()
            .await
            .as_ref()
            .is_some_and(|worker| !worker.task.is_finished())
    }

    pub async fn stop(&self) {
        let mut running = self.running.lock().await;
        if let Some(worker) = running.take() {
            worker.cancel.cancel();
            // Let an already executing validated tool finish and retain its audit.
            let _ = worker.task.await;
        }
    }
}

/// The same loop is exercised with a scripted backend and short clock periods
/// in tests; production supplies tick_once and the fixed 15-minute interval.
pub(super) async fn worker<F, Fut>(
    pool: SqlitePool,
    token: CancellationToken,
    tick_every: Duration,
    scan_every: Duration,
    execute: F,
) where
    F: Fn(SqlitePool, CancellationToken) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let mut tick = tokio::time::interval(tick_every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut next_scan = tokio::time::Instant::now();
    loop {
        tokio::select! {
            biased;
            _ = token.cancelled() => break,
            _ = tick.tick() => {}
        }
        // Paused/L0 installs neither scan nor construct a model backend.
        if !enabled(&pool).await.unwrap_or(false) {
            continue;
        }
        if tokio::time::Instant::now() >= next_scan {
            match scan(&pool).await {
                Ok(()) => next_scan = tokio::time::Instant::now() + scan_every,
                Err(_) => {
                    log::warn!("Agent background work scan failed");
                    continue;
                }
            }
        }
        if execute(pool.clone(), token.clone()).await.is_err() {
            // No target text, arguments or provider errors in logs.
            log::warn!("Agent background tick failed");
        }
    }
}

async fn enabled(pool: &SqlitePool) -> Result<bool, String> {
    let policy = AutonomyRepo::load_policy(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(!policy.paused
        && Step::ALL.into_iter().any(|step| {
            matches!(
                policy.mode_of(step),
                StepMode::Auto | StepMode::Suggest | StepMode::ReviewWindow { .. }
            )
        }))
}

/// Why a profile entered the durable queue. The newest event wins when work
/// coalesces; a scan never overwrites an event that is already waiting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    IntakeBatch,
    Registration,
    Inbound,
    MatchStatus,
    DueStep,
    Scan,
    Retry,
}

impl Trigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Trigger::IntakeBatch => "intake_batch",
            Trigger::Registration => "registration",
            Trigger::Inbound => "inbound",
            Trigger::MatchStatus => "match_status",
            Trigger::DueStep => "due_step",
            Trigger::Scan => "scan",
            Trigger::Retry => "retry",
        }
    }
}

/// The one place that writes work. Events bump the generation and replace the
/// reason; the scan uses `DO NOTHING` so it cannot hide a waiting event.
pub(crate) async fn enqueue(
    pool: &SqlitePool,
    profile_id: &str,
    trigger: Trigger,
) -> Result<(), String> {
    enqueue_with(pool, profile_id, trigger, None).await
}

async fn enqueue_with(
    pool: &SqlitePool,
    profile_id: &str,
    trigger: Trigger,
    batch_id: Option<&str>,
) -> Result<(), String> {
    let conflict = if trigger == Trigger::Scan {
        "DO NOTHING".to_string()
    } else if batch_id.is_some() {
        "DO UPDATE SET batch_id=excluded.batch_id, generation=mm_agent_work.generation+1, reason=excluded.reason".to_string()
    } else {
        "DO UPDATE SET generation=mm_agent_work.generation+1, reason=excluded.reason".to_string()
    };
    let sql = if batch_id.is_some() {
        format!("INSERT INTO mm_agent_work(org_id, profile_id, batch_id, reason) VALUES (?, ?, ?, ?) ON CONFLICT(org_id, profile_id) {conflict}")
    } else {
        format!("INSERT INTO mm_agent_work(org_id, profile_id, reason) VALUES (?, ?, ?) ON CONFLICT(org_id, profile_id) {conflict}")
    };
    let mut query = sqlx::query(&sql).bind(ORG).bind(profile_id);
    if let Some(batch_id) = batch_id {
        query = query.bind(batch_id);
    }
    query
        .bind(trigger.as_str())
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Called only after the whole intake batch has completed, including extraction
/// and deterministic acceptance. Queueing never starts a second concurrent run.
pub(crate) async fn enqueue_batch(pool: &SqlitePool, batch_id: &str) -> Result<(), String> {
    let profiles: Vec<String> = sqlx::query_scalar(
        "SELECT n.profile_id FROM mm_intake_notes n
         JOIN mm_profiles p ON p.id=n.profile_id AND p.org_id=n.org_id
         WHERE n.org_id='default' AND n.batch_id=? AND p.status='active'
         ORDER BY n.profile_id",
    )
    .bind(batch_id)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    for profile_id in profiles {
        enqueue_with(pool, &profile_id, Trigger::IntakeBatch, Some(batch_id)).await?;
    }
    Ok(())
}

/// Profiles with something the agent can act on. A profile whose run ended idle
/// stays out until an event arrives.
async fn actionable_profiles(pool: &SqlitePool) -> Result<Vec<String>, String> {
    sqlx::query_scalar(
        "SELECT p.id FROM mm_profiles p
         WHERE p.org_id='default' AND p.status='active' AND (
           EXISTS (SELECT 1 FROM mm_intake_notes n
                   WHERE n.org_id=p.org_id AND n.profile_id=p.id
                     AND NOT EXISTS (SELECT 1 FROM mm_ai_runs r
                                     WHERE r.profile_id=p.id AND r.kind='extract'))
           OR EXISTS (SELECT 1 FROM mm_ai_suggestions s
                      WHERE s.profile_id=p.id AND s.status='pending')
           OR (NOT EXISTS (SELECT 1 FROM mm_matches m
                           WHERE m.org_id=p.org_id AND (m.profile_a=p.id OR m.profile_b=p.id))
               AND EXISTS (SELECT 1 FROM mm_rule_sets rs
                           WHERE rs.org_id=p.org_id AND rs.archived=0)
               AND NOT EXISTS (SELECT 1 FROM mm_agent_steps s
                               JOIN mm_agent_runs r ON r.id=s.run_id
                               WHERE r.org_id=p.org_id AND r.profile_id=p.id
                                 AND s.status='executed'
                                 AND s.action LIKE '%\"tool\":\"find_matches\"%'))
           OR EXISTS (SELECT 1 FROM mm_matches m
                      WHERE m.org_id=p.org_id AND (m.profile_a=p.id OR m.profile_b=p.id)
                        AND m.outcome IS NULL AND m.status='feedback')
           OR EXISTS (SELECT 1 FROM mm_matches m
                      WHERE m.org_id=p.org_id AND (m.profile_a=p.id OR m.profile_b=p.id)
                        AND m.outcome IS NOT NULL
                        AND m.status IN ('contact_exchanged','conversation','meeting','feedback'))
         )
         ORDER BY p.id",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())
}

/// Periodic scan, also performed at startup. Existing queued work keeps its
/// place; only actionable profiles are added.
pub(crate) async fn scan(pool: &SqlitePool) -> Result<(), String> {
    for profile_id in actionable_profiles(pool).await? {
        enqueue(pool, &profile_id, Trigger::Scan).await?;
    }
    // Follow-up eligibility depends on links, match state and reminder history,
    // so it is evaluated by the same code the tool uses.
    let candidates: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT p.id FROM mm_profiles p
         WHERE p.org_id='default' AND p.status='active' AND (
           EXISTS (SELECT 1 FROM mm_telegram_links l
                   WHERE l.profile_id=p.id AND l.consented_at IS NOT NULL
                     AND l.notifications_enabled=1)
           OR EXISTS (SELECT 1 FROM mm_matches m
                      JOIN mm_telegram_links l ON l.profile_id IN (m.profile_a, m.profile_b)
                      WHERE (m.profile_a=p.id OR m.profile_b=p.id)
                        AND l.consented_at IS NOT NULL AND l.notifications_enabled=1)
         )
         ORDER BY p.id",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    for profile_id in candidates {
        if !crate::telegram::follow_up::due_for_target(pool, &profile_id)
            .await?
            .is_empty()
        {
            enqueue(pool, &profile_id, Trigger::Scan).await?;
        }
    }
    Ok(())
}

/// One scan and one scheduler tick, for `matchwise daemon --once`.
pub async fn run_once(pool: &SqlitePool) -> Result<(), String> {
    if enabled(pool).await? {
        scan(pool).await?;
    }
    tick_once(pool, &CancellationToken::new()).await
}

struct Work {
    id: i64,
    profile_id: String,
    batch_id: Option<String>,
    generation: i64,
    reason: Option<String>,
}

/// Pick the first queued profile the current policy may run. Events bypass the
/// per-profile cooldown; scan and retry do not.
async fn selectable_work(
    pool: &SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<Work>, String> {
    let policy = AutonomyRepo::load_policy(pool)
        .await
        .map_err(|e| e.to_string())?;
    let rows = sqlx::query(
        "SELECT w.id, w.profile_id, w.batch_id, w.generation, w.reason FROM mm_agent_work w
         JOIN mm_profiles p ON p.id=w.profile_id AND p.org_id=w.org_id
         WHERE w.org_id='default' AND p.status='active' AND NOT EXISTS (
           SELECT 1 FROM mm_agent_runs r JOIN mm_agent_steps s ON s.run_id=r.id
           WHERE r.org_id=w.org_id AND r.profile_id=w.profile_id
             AND s.kind='review' AND s.status IN ('proposed', 'scheduled'))
         ORDER BY w.id",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let day_ago = (now - chrono::Duration::seconds(86_400)).to_rfc3339();
    let cooldown =
        now - chrono::Duration::minutes(i64::from(policy.budgets.profile_cooldown_minutes));
    for row in rows {
        let profile_id: String = row.get("profile_id");
        let reason: Option<String> = row.get("reason");
        let runs_today: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM mm_agent_runs WHERE org_id=? AND profile_id=? AND created_at>?",
        )
        .bind(ORG)
        .bind(&profile_id)
        .bind(&day_ago)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
        if !policy.budgets.profile_run_allowed(runs_today as u64) {
            continue;
        }
        if matches!(reason.as_deref(), Some("scan" | "retry")) {
            let last_finished: Option<String> = sqlx::query_scalar(
                "SELECT MAX(finished_at) FROM mm_agent_runs WHERE org_id=? AND profile_id=? AND finished_at IS NOT NULL",
            )
            .bind(ORG)
            .bind(&profile_id)
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string())?;
            if last_finished.is_some_and(|finished| finished > cooldown.to_rfc3339()) {
                continue;
            }
        }
        return Ok(Some(Work {
            id: row.get("id"),
            profile_id,
            batch_id: row.get("batch_id"),
            generation: row.get("generation"),
            reason,
        }));
    }
    Ok(None)
}

pub(crate) async fn tick_once(pool: &SqlitePool, cancel: &CancellationToken) -> Result<(), String> {
    let Ok(_guard) = runtime_lock().try_lock() else {
        return Ok(());
    };
    if !enabled(pool).await? || cancel.is_cancelled() {
        return Ok(());
    }
    let has_work = selectable_work(pool, chrono::Utc::now()).await?.is_some();
    let has_due: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM mm_agent_steps s JOIN mm_agent_runs r ON r.id=s.run_id WHERE r.org_id='default' AND s.status='scheduled' AND s.due_at<=?)")
        .bind(chrono::Utc::now().timestamp()).fetch_one(pool).await.map_err(|e| e.to_string())?;
    if !has_work && !has_due {
        return Ok(());
    }
    if crate::runtime::circuit::is_open(pool, chrono::Utc::now().timestamp()).await {
        return Ok(());
    }
    // Gate validation precedes construction and any model call. Closed gates
    // leave work pending for a later tick after the matchmaker enables AI.
    let locale = Locale::parse_or_default("");
    let Ok((config, mode, backend)) = prepare_for(pool, locale).await else {
        return Ok(());
    };
    let session = Session {
        backend: backend.as_ref(),
        provider: config.provider.clone(),
        model: config.model.clone(),
        mode,
        locale,
        agent_config: Some(config),
    };
    process_next(pool, &session, cancel).await
}

/// Caller holds runtime_lock, shared with manual runs and proposal decisions.
pub(crate) async fn process_next(
    pool: &SqlitePool,
    session: &Session<'_>,
    cancel: &CancellationToken,
) -> Result<(), String> {
    if !enabled(pool).await? || cancel.is_cancelled() || ensure_open(pool, session).await.is_err() {
        return Ok(());
    }
    // Due receipts take priority and consume no new model turns.
    if super::process_due(pool, session, cancel).await? {
        return Ok(());
    }
    // Inactive targets cannot block the queue. Pending proposals defer that
    // subject until a person decides them, preventing repeated proposal copies.
    sqlx::query(
        "DELETE FROM mm_agent_work WHERE org_id='default' AND profile_id IN
                 (SELECT id FROM mm_profiles WHERE status<>'active')",
    )
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    let Some(work) = selectable_work(pool, chrono::Utc::now()).await? else {
        return Ok(());
    };
    let (_, outcome) = run_subject_cancellable(
        pool,
        session,
        &work.profile_id,
        work.batch_id.as_deref(),
        work.reason.as_deref(),
        cancel,
    )
    .await?;
    // Pausing or stopping preserves work unchanged; it can be retried after resume.
    if cancel.is_cancelled() || ensure_open(pool, session).await.is_err() {
        return Ok(());
    }
    if outcome == "finished" {
        sqlx::query("DELETE FROM mm_agent_work WHERE id=? AND generation=?")
            .bind(work.id)
            .bind(work.generation)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
    } else {
        // Keep the item but let the next selection apply cooldown. An event that
        // arrived during the run keeps its own reason and generation.
        sqlx::query("UPDATE mm_agent_work SET reason='retry' WHERE id=? AND generation=?")
            .bind(work.id)
            .bind(work.generation)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}
