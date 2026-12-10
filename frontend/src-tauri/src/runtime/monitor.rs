//! The anomaly monitor: one daemon task every 30 seconds that turns a bad signal into a bounded, audited pause.
//!
//! An automatic pause clears itself after a 30-minute cooldown, re-checking the same trigger against only the data
//! recorded since it began. Three automatic pauses for the same reason within six hours make the pause operator-only.
//! The same task keeps the gate/paused alerts, the daily digest and the registration-surge suspension.

use std::time::Duration;

use chrono::Timelike;
use sqlx::SqlitePool;
use tokio_util::sync::CancellationToken;

use super::{circuit, metrics, ops, spend};
use crate::ai::repo;
use crate::mm::autonomy_repo::AutonomyRepo;
use crate::mm::repository::ORG;
use crate::telegram::alerts::Alerter;
use crate::telegram::repo as tg_repo;

pub const TICK: Duration = Duration::from_secs(30);
pub const COOLDOWN_SECS: i64 = 30 * 60;
pub const STICKY_WINDOW_SECS: i64 = 6 * 3600;
pub const STICKY_COUNT: i64 = 3;
pub const REGISTRATION_SUSPEND_SECS: i64 = 30 * 60;
pub const USAGE_WINDOW: usize = 20;
pub const RATE_LIMIT_BURST: i64 = 10;
pub const SPEND_TRIGGER_RATIO: f64 = 0.8;

pub const REASON_USAGE_FAILURES: &str = "usage_failures";
pub const REASON_RUN_FAILURES: &str = "run_failures";
pub const REASON_RATE_LIMIT: &str = "rate_limit_burst";
pub const REASON_DUPLICATE_OUTBOUND: &str = "duplicate_outbound";
pub const REASON_SPEND_CAP: &str = "spend_cap";

/// The Phase 5 outbound kinds that are deduplicated per UTC day. A second `sent` row for one of these in the same
/// day is a bug the monitor must surface.
pub const DEDUPED_KINDS: [&str; 4] = ["introduction", "agent_message", "request_info", "intro_reminder"];

// ------------------------------------------------------------------ pure triggers

/// More than half of the last 20 usage rows are non-`ok`. Fewer than 20 rows never trigger.
pub fn usage_failures(rows: &[String]) -> bool {
    if rows.len() < USAGE_WINDOW {
        return false;
    }
    let failures = rows[..USAGE_WINDOW].iter().filter(|outcome| *outcome != "ok").count();
    failures * 2 > USAGE_WINDOW
}

/// More than ten `rate_limited` rows in the last minute.
pub fn rate_limit_burst(count: i64) -> bool {
    count > RATE_LIMIT_BURST
}

/// The last five finished runs all failed (newest first).
pub fn run_failure_streak(statuses: &[String]) -> bool {
    statuses.len() >= 5 && statuses[..5].iter().all(|status| status == "failed")
}

/// Spend above 80% of a positive cap.
pub fn spend_over_cap(spend_usd: f64, cap_usd: f64) -> bool {
    cap_usd > 0.0 && spend_usd > cap_usd * SPEND_TRIGGER_RATIO
}

/// Number of `(profile, match, kind, day)` groups with two or more sent rows.
pub fn duplicate_groups(rows: &[(String, Option<String>, String, String)]) -> usize {
    let mut counts: std::collections::BTreeMap<(String, String, String, String), usize> =
        std::collections::BTreeMap::new();
    for (profile, matched, kind, day) in rows {
        *counts
            .entry((profile.clone(), matched.clone().unwrap_or_default(), kind.clone(), day.clone()))
            .or_insert(0) += 1;
    }
    counts.values().filter(|count| **count >= 2).count()
}

/// The p95 of 168 hourly buckets (zeros included), nearest-rank.
pub fn p95(buckets: &[i64]) -> f64 {
    if buckets.is_empty() {
        return 0.0;
    }
    let mut sorted = buckets.to_vec();
    sorted.sort_unstable();
    let rank = ((sorted.len() as f64) * 0.95).ceil() as usize;
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)] as f64
}

/// `max(5, 3 × p95)`.
pub fn surge_threshold(p95: f64) -> f64 {
    (3.0 * p95).max(5.0)
}

pub fn registration_surge(current_hour: i64, buckets: &[i64]) -> bool {
    (current_hour as f64) > surge_threshold(p95(buckets))
}

// ------------------------------------------------------------------ database evaluation

pub struct Trigger {
    pub reason: &'static str,
}

/// Evaluate every trigger against data recorded at or after `since`; `spend` always uses the absolute 24h.
pub async fn evaluate(pool: &SqlitePool, since: i64, now: i64) -> Result<Vec<Trigger>, String> {
    let mut triggers = Vec::new();

    // Trigger 1 needs at least 20 rows within the last hour, even when re-checking after a longer pause.
    let usage = repo::usage_since(pool, since.max(now - 3600)).await.map_err(|e| e.to_string())?;
    let outcomes: Vec<String> = usage.iter().map(|row| row.outcome.clone()).collect();
    if usage_failures(&outcomes) {
        triggers.push(Trigger { reason: REASON_USAGE_FAILURES });
    }
    let rate_limited = usage
        .iter()
        .filter(|row| row.at >= now - 60 && row.outcome == "rate_limited")
        .count() as i64;
    if rate_limit_burst(rate_limited) {
        triggers.push(Trigger { reason: REASON_RATE_LIMIT });
    }

    let finished: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM mm_agent_runs WHERE org_id=? AND status!='running' AND created_at>=? ORDER BY id DESC LIMIT 5",
    )
    .bind(ORG)
    .bind(chrono::DateTime::<chrono::Utc>::from_timestamp(since, 0).unwrap_or_default().to_rfc3339())
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    if run_failure_streak(&finished) {
        triggers.push(Trigger { reason: REASON_RUN_FAILURES });
    }

    let since_text = chrono::DateTime::<chrono::Utc>::from_timestamp(since, 0)
        .unwrap_or_default()
        .to_rfc3339();
    let dup_rows: Vec<(String, Option<String>, String, String)> = sqlx::query_as(
        "SELECT profile_id, match_id, kind, substr(sent_at, 1, 10) FROM mm_outbox
         WHERE status='sent' AND sent_at>=? AND kind IN ('introduction','agent_message','request_info','intro_reminder')",
    )
    .bind(&since_text)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    if duplicate_groups(&dup_rows) > 0 {
        metrics::inc_invariant("duplicate_outbound");
        triggers.push(Trigger { reason: REASON_DUPLICATE_OUTBOUND });
    }

    let cap = spend::cap_usd(pool).await?;
    let spend_usd = spend::spend_usd_24h(pool, now).await?;
    if spend_over_cap(spend_usd, cap) {
        triggers.push(Trigger { reason: REASON_SPEND_CAP });
    }
    Ok(triggers)
}

// ------------------------------------------------------------------ pause lifecycle

async fn prior_auto_pauses(pool: &SqlitePool, reason: &str, now: i64) -> i64 {
    let since = chrono::DateTime::<chrono::Utc>::from_timestamp(now - STICKY_WINDOW_SECS, 0)
        .unwrap_or_default()
        .to_rfc3339();
    sqlx::query_scalar("SELECT COUNT(*) FROM mm_audit_log WHERE action='agent_auto_paused' AND detail=? AND at>=?")
        .bind(reason)
        .bind(since)
        .fetch_one(pool)
        .await
        .unwrap_or(0)
}

async fn start_auto_pause(pool: &SqlitePool, alerter: &Alerter, reason: &str, now: i64) -> Result<(), String> {
    let prior = prior_auto_pauses(pool, reason, now).await;
    ops::set_auto_pause(pool, reason, now, now + COOLDOWN_SECS).await?;
    metrics::inc_auto_pause(reason);
    log::warn!("agent auto-paused: {reason}");
    if prior + 1 >= STICKY_COUNT {
        // Operator-only from now on: drop the meta so nothing resumes it automatically.
        tg_repo::delete_meta(pool, ops::AUTO_PAUSE_KEY).await.map_err(|e| e.to_string())?;
        alerter
            .alert(
                "auto_pause_sticky",
                &format!("The agent auto-paused for {reason} {STICKY_COUNT} times in six hours. It stays paused until an operator resumes it."),
            )
            .await;
        log::warn!("auto-pause is now sticky: {reason}");
    } else {
        alerter
            .alert(
                &format!("auto_pause:{reason}"),
                &format!("The agent auto-paused for {reason}. It will resume automatically after 30 minutes if the signal clears."),
            )
            .await;
    }
    Ok(())
}

async fn extend(pool: &SqlitePool, meta: &ops::AutoPause, now: i64) -> Result<(), String> {
    let next = ops::AutoPause { reason: meta.reason.clone(), at: meta.at, until: now + COOLDOWN_SECS };
    tg_repo::set_meta(pool, ops::AUTO_PAUSE_KEY, &serde_json::to_string(&next).map_err(|e| e.to_string())?)
        .await
        .map_err(|e| e.to_string())
}

/// One monitor pass. Pure enough to drive from a test with a fixed clock.
pub(crate) async fn tick(pool: &SqlitePool, alerter: &Alerter, seen: &mut Seen, now: i64) -> Result<(), String> {
    let _ = repo::purge_usage(pool, now - 8 * 86_400).await;

    let policy = AutonomyRepo::load_policy(pool).await.map_err(|e| e.to_string())?;
    let auto_pause = ops::auto_pause_meta(pool).await?;

    match (&auto_pause, policy.paused) {
        (Some(meta), true) => {
            if meta.until <= now {
                let triggers = evaluate(pool, meta.at, now).await?;
                if let Some(trigger) = triggers.iter().find(|t| t.reason == meta.reason) {
                    let _ = trigger;
                    extend(pool, meta, now).await?;
                    log::info!("auto-pause extended: {}", meta.reason);
                } else {
                    ops::clear_auto_pause(pool).await?;
                    alerter.alert("auto_resumed", "The agent resumed: the signal that paused it has cleared.").await;
                    log::info!("auto-pause cleared: {}", meta.reason);
                }
            }
        }
        (Some(_), false) => {
            // Something else (for example the desktop) resumed the agent: drop the stale meta.
            tg_repo::delete_meta(pool, ops::AUTO_PAUSE_KEY).await.map_err(|e| e.to_string())?;
        }
        (None, false) => {
            let triggers = evaluate(pool, now - 86_400, now).await?;
            if let Some(trigger) = triggers.first() {
                start_auto_pause(pool, alerter, trigger.reason, now).await?;
            }
        }
        (None, true) => {}
    }

    // Registration surge: suspend self-registration only; invitations and existing chats keep working.
    let suspended_until = ops::registration_suspended_until(pool).await?;
    match suspended_until {
        Some(until) if until <= now => {
            if registration_surge_now(pool, now).await? {
                ops::suspend_registration(pool, now + REGISTRATION_SUSPEND_SECS).await?;
            } else {
                tg_repo::delete_meta(pool, ops::REGISTRATION_SUSPENDED_KEY).await.map_err(|e| e.to_string())?;
                log::info!("self-registration resumed");
            }
        }
        None => {
            if registration_surge_now(pool, now).await? {
                ops::suspend_registration(pool, now + REGISTRATION_SUSPEND_SECS).await?;
                alerter
                    .alert(
                        "registration_surge",
                        "Self-registration is surging; it is suspended for 30 minutes. Invitations still work.",
                    )
                    .await;
            }
        }
        _ => {}
    }

    // The gate-closed and paused alerts stay as they were.
    if seen.paused == Some(false) && policy.paused {
        alerter.alert("paused", "The agent is paused; no model calls will start.").await;
    }
    seen.paused = Some(policy.paused);
    if let Ok(gate) = crate::mm::autonomy::ai_gate(pool).await {
        if gate != matchmaking_core::autonomy::AiGate::Open {
            alerter.alert("gate_closed", "The AI gate is closed (consent or key missing); the agent cannot run.").await;
        }
    }

    // Circuit transitions are logged and alerted once per opening.
    let state = circuit::state(pool, now).await;
    if state == circuit::State::Open && seen.circuit != Some(circuit::State::Open) {
        log::warn!("model circuit opened");
        alerter
            .alert("circuit_open", "The model circuit opened after repeated failures; model calls are paused until it recovers.")
            .await;
    } else if state != circuit::State::Open && seen.circuit == Some(circuit::State::Open) {
        log::info!("model circuit closed");
    }
    seen.circuit = Some(state);

    // Daily digest at 09:00 UTC.
    let at = chrono::DateTime::<chrono::Utc>::from_timestamp(now, 0).unwrap_or_default();
    let today = at.format("%Y-%m-%d").to_string();
    if at.hour() >= 9 && tg_repo::get_meta(pool, "digest_day").await.ok().flatten().as_deref() != Some(today.as_str()) {
        let _ = tg_repo::set_meta(pool, "digest_day", &today).await;
        if let Ok(text) = ops::digest_text(pool).await {
            alerter.alert(&format!("digest:{today}"), &text).await;
        }
    }
    Ok(())
}

async fn registration_surge_now(pool: &SqlitePool, now: i64) -> Result<bool, String> {
    let current: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_registrations WHERE started_at >= ?")
        .bind(chrono::DateTime::<chrono::Utc>::from_timestamp(now - 3600, 0).unwrap_or_default().to_rfc3339())
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    let rows: Vec<String> = sqlx::query_scalar("SELECT started_at FROM mm_registrations WHERE started_at >= ?")
        .bind(chrono::DateTime::<chrono::Utc>::from_timestamp(now - 168 * 3600, 0).unwrap_or_default().to_rfc3339())
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
    let mut buckets = vec![0i64; 168];
    for text in rows {
        if let Ok(at) = chrono::DateTime::parse_from_rfc3339(&text) {
            let age = now - at.timestamp();
            // The current hour is the numerator; the 168 buckets are the previous seven days.
            if (3600..=168 * 3600).contains(&age) {
                let index = (age / 3600) as usize;
                buckets[(index - 1).min(167)] += 1;
            }
        }
    }
    Ok(registration_surge(current, &buckets))
}

#[derive(Default)]
struct Seen {
    paused: Option<bool>,
    circuit: Option<circuit::State>,
}

pub(crate) async fn run_loop(pool: SqlitePool, alerter: std::sync::Arc<Alerter>, cancel: CancellationToken) {
    let mut seen = Seen::default();
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = ticker.tick() => {}
        }
        let now = chrono::Utc::now().timestamp();
        if let Err(error) = tick(&pool, alerter.as_ref(), &mut seen, now).await {
            log::warn!("anomaly monitor tick failed: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use crate::telegram::api::{BotInfo, FileInfo, TelegramApi, TgError};
    use crate::telegram::types::{Keyboard, Update};

    #[derive(Default)]
    struct FakeApi {
        sent: Mutex<Vec<(i64, String)>>,
    }

    #[async_trait::async_trait]
    impl TelegramApi for FakeApi {
        async fn get_me(&self) -> Result<BotInfo, TgError> {
            Ok(BotInfo { id: 1, username: "test_bot".into() })
        }
        async fn get_updates(&self, _offset: i64, _timeout: u32) -> Result<Vec<Update>, TgError> {
            Ok(vec![])
        }
        async fn send_message(&self, chat_id: i64, html: &str, _keyboard: Option<&Keyboard>) -> Result<i64, TgError> {
            self.sent.lock().unwrap().push((chat_id, html.to_string()));
            Ok(1)
        }
        async fn answer_callback(&self, _id: &str, _text: Option<&str>) -> Result<(), TgError> {
            Ok(())
        }
        async fn edit_markup(&self, _chat_id: i64, _message_id: i64, _keyboard: Option<&Keyboard>) -> Result<(), TgError> {
            Ok(())
        }
        async fn set_commands(&self) -> Result<(), TgError> {
            Ok(())
        }
        async fn get_file(&self, file_id: &str) -> Result<FileInfo, TgError> {
            Ok(FileInfo { file_id: file_id.into(), file_path: file_id.into(), file_size: Some(0) })
        }
        async fn download_file(&self, _file: &FileInfo) -> Result<Vec<u8>, TgError> {
            Ok(vec![])
        }
    }

    async fn test_pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    fn alerter(pool: &SqlitePool) -> (Alerter, Arc<FakeApi>) {
        let api = Arc::new(FakeApi::default());
        let alerter = Alerter::new(pool.clone(), api.clone(), vec![1], true, Duration::from_secs(3600));
        (alerter, api)
    }

    async fn add_usage(pool: &SqlitePool, at: i64, outcome: &str) {
        sqlx::query("INSERT INTO mm_model_usage (org_id, at, kind, outcome, input_chars, output_chars) VALUES ('default', ?, 'agent', ?, 10, 10)")
            .bind(at)
            .bind(outcome)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn add_profile(pool: &SqlitePool, id: &str) {
        crate::mm::repository::MmRepository::insert_profile_with_status(pool, &matchmaking_core::Profile::new(id), "draft")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn auto_pause_then_cooldown_then_resume_when_cleared() {
        let pool = test_pool().await;
        let (alerter, _api) = alerter(&pool);
        let mut seen = Seen::default();
        let now = chrono::Utc::now().timestamp();
        for i in 0..20 {
            add_usage(&pool, now - 200 + i, "server").await;
        }
        tick(&pool, &alerter, &mut seen, now).await.unwrap();
        let policy = AutonomyRepo::load_policy(&pool).await.unwrap();
        assert!(policy.paused);
        let meta = ops::auto_pause_meta(&pool).await.unwrap().expect("auto pause meta");
        assert_eq!(meta.reason, REASON_USAGE_FAILURES);

        // The signal clears: twenty good rows after the pause began.
        for i in 0..20 {
            add_usage(&pool, now + 10 + i, "ok").await;
        }
        tick(&pool, &alerter, &mut seen, meta.until + 1).await.unwrap();
        assert!(!AutonomyRepo::load_policy(&pool).await.unwrap().paused);
        assert!(ops::auto_pause_meta(&pool).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn spend_pause_is_extended_while_the_cap_stays_exceeded() {
        let pool = test_pool().await;
        let (alerter, _api) = alerter(&pool);
        let mut seen = Seen::default();
        tg_repo::set_meta(&pool, spend::CAP_KEY, "1").await.unwrap();
        tg_repo::set_meta(&pool, spend::PRICE_INPUT_KEY, "1").await.unwrap();
        let now = chrono::Utc::now().timestamp();
        add_usage(&pool, now - 10, "ok").await;
        sqlx::query("UPDATE mm_model_usage SET input_chars = 4000000").execute(&pool).await.unwrap();
        tick(&pool, &alerter, &mut seen, now).await.unwrap();
        let meta = ops::auto_pause_meta(&pool).await.unwrap().expect("auto pause meta");
        assert_eq!(meta.reason, REASON_SPEND_CAP);
        tick(&pool, &alerter, &mut seen, meta.until + 1).await.unwrap();
        let extended = ops::auto_pause_meta(&pool).await.unwrap().expect("still paused");
        assert_eq!(extended.at, meta.at);
        assert!(extended.until > meta.until);
    }

    #[tokio::test]
    async fn third_pause_within_six_hours_is_operator_only() {
        let pool = test_pool().await;
        let (alerter, api) = alerter(&pool);
        let mut seen = Seen::default();
        let now = chrono::Utc::now().timestamp();
        for i in 0..2 {
            sqlx::query("INSERT INTO mm_audit_log (org_id, actor, action, entity, entity_id, detail, at) VALUES ('default','system','agent_auto_paused','policy','autonomy',?,?)")
                .bind(REASON_USAGE_FAILURES)
                .bind(chrono::DateTime::<chrono::Utc>::from_timestamp(now - 1000 + i, 0).unwrap().to_rfc3339())
                .execute(&pool)
                .await
                .unwrap();
        }
        for i in 0..20 {
            add_usage(&pool, now - 200 + i, "server").await;
        }
        tick(&pool, &alerter, &mut seen, now).await.unwrap();
        assert!(AutonomyRepo::load_policy(&pool).await.unwrap().paused);
        assert!(ops::auto_pause_meta(&pool).await.unwrap().is_none(), "sticky pause has no meta");
        assert!(api.sent.lock().unwrap().iter().any(|(_, text)| text.contains("stays paused until an operator")));
    }

    #[tokio::test]
    async fn operator_pause_clears_the_meta_and_survives_expiry() {
        let pool = test_pool().await;
        let (alerter, _api) = alerter(&pool);
        let mut seen = Seen::default();
        let now = chrono::Utc::now().timestamp();
        for i in 0..20 {
            add_usage(&pool, now - 200 + i, "server").await;
        }
        tick(&pool, &alerter, &mut seen, now).await.unwrap();
        let meta = ops::auto_pause_meta(&pool).await.unwrap().unwrap();
        ops::pause(&pool, ops::Source::AdminApi, None).await.unwrap();
        assert!(ops::auto_pause_meta(&pool).await.unwrap().is_none());
        tick(&pool, &alerter, &mut seen, meta.until + 3600).await.unwrap();
        assert!(AutonomyRepo::load_policy(&pool).await.unwrap().paused);
    }

    #[tokio::test]
    async fn duplicate_outbound_pauses_once_and_alerts_once() {
        let pool = test_pool().await;
        let (alerter, api) = alerter(&pool);
        let mut seen = Seen::default();
        add_profile(&pool, "p1").await;
        let now = chrono::Utc::now().timestamp();
        let at = chrono::DateTime::<chrono::Utc>::from_timestamp(now - 100, 0).unwrap().to_rfc3339();
        for _ in 0..2 {
            sqlx::query("INSERT INTO mm_outbox (profile_id, kind, text, match_id, status, attempts, next_attempt_at, created_at, sent_at, actor) VALUES ('p1','introduction','x','m1','sent',1,?,?,?,'system')")
                .bind(&at)
                .bind(&at)
                .bind(&at)
                .execute(&pool)
                .await
                .unwrap();
        }
        tick(&pool, &alerter, &mut seen, now).await.unwrap();
        let meta = ops::auto_pause_meta(&pool).await.unwrap().expect("paused");
        assert_eq!(meta.reason, REASON_DUPLICATE_OUTBOUND);
        let auto_pause_alerts = api
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, text)| text.contains("auto-paused for duplicate_outbound"))
            .count();
        assert_eq!(auto_pause_alerts, 1);
    }

    #[tokio::test]
    async fn registration_surge_suspends_and_lifts() {
        let pool = test_pool().await;
        let (alerter, _api) = alerter(&pool);
        let mut seen = Seen::default();
        tg_repo::set_meta(&pool, "telegram_open_registration", "1").await.unwrap();
        let now = chrono::Utc::now().timestamp();
        for i in 0..6 {
            let id = format!("rp{i}");
            add_profile(&pool, &id).await;
            sqlx::query("INSERT INTO mm_registrations (chat_id, telegram_user_id, profile_id, state, locale, started_at, updated_at) VALUES (?, ?, ?, 'collecting', 'fa', ?, ?)")
                .bind(1000 + i)
                .bind(1000 + i)
                .bind(&id)
                .bind(chrono::DateTime::<chrono::Utc>::from_timestamp(now - 600, 0).unwrap().to_rfc3339())
                .bind(chrono::DateTime::<chrono::Utc>::from_timestamp(now - 600, 0).unwrap().to_rfc3339())
                .execute(&pool)
                .await
                .unwrap();
        }
        assert!(crate::telegram::registration::enabled(&pool).await.unwrap());
        tick(&pool, &alerter, &mut seen, now).await.unwrap();
        assert!(ops::registration_suspended_until(&pool).await.unwrap().is_some());
        assert!(!crate::telegram::registration::enabled(&pool).await.unwrap());
        // Invitation-only behaviour is unaffected by the suspension flag itself.
        assert!(crate::telegram::registration::configured_open(&pool).await.unwrap());

        // A later tick after the hour window has emptied lifts the suspension.
        tick(&pool, &alerter, &mut seen, now + 3600 + 100).await.unwrap();
        assert!(ops::registration_suspended_until(&pool).await.unwrap().is_none());
        assert!(crate::telegram::registration::enabled(&pool).await.unwrap());
    }

    #[tokio::test]
    async fn rate_limit_burst_pauses_once_and_resumes() {
        let pool = test_pool().await;
        let (alerter, api) = alerter(&pool);
        let mut seen = Seen::default();
        let now = chrono::Utc::now().timestamp();
        for i in 0..11 {
            add_usage(&pool, now - 30 + i, "rate_limited").await;
        }
        tick(&pool, &alerter, &mut seen, now).await.unwrap();
        let meta = ops::auto_pause_meta(&pool).await.unwrap().expect("paused");
        assert_eq!(meta.reason, REASON_RATE_LIMIT);
        let alerts = api
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, text)| text.contains("auto-paused for rate_limit_burst"))
            .count();
        assert_eq!(alerts, 1);

        // After the cooldown the burst is outside the 60s window, so the trigger has cleared.
        tick(&pool, &alerter, &mut seen, meta.until + 1).await.unwrap();
        assert!(!AutonomyRepo::load_policy(&pool).await.unwrap().paused);
        assert!(ops::auto_pause_meta(&pool).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn five_server_errors_alert_the_circuit_once() {
        let pool = test_pool().await;
        let (alerter, api) = alerter(&pool);
        let mut seen = Seen::default();
        let now = chrono::Utc::now().timestamp();
        for i in 0..5 {
            add_usage(&pool, now - 10 + i, "server").await;
        }
        tick(&pool, &alerter, &mut seen, now).await.unwrap();
        let circuit_alerts = |api: &FakeApi| {
            api.sent
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, text)| text.contains("model circuit opened"))
                .count()
        };
        assert_eq!(circuit_alerts(&api), 1);
        // A second tick while the circuit is still open does not repeat the alert.
        tick(&pool, &alerter, &mut seen, now + 1).await.unwrap();
        assert_eq!(circuit_alerts(&api), 1);
    }

    fn outcomes(failures: usize, ok: usize) -> Vec<String> {
        let mut rows = vec!["server".to_string(); failures];
        rows.extend(std::iter::repeat("ok".to_string()).take(ok));
        rows
    }

    #[test]
    fn usage_failures_needs_twenty_rows_and_over_half_bad() {
        assert!(!usage_failures(&outcomes(10, 9)));
        assert!(!usage_failures(&outcomes(10, 10))); // exactly half is not over half
        assert!(usage_failures(&outcomes(11, 9)));
        assert!(usage_failures(&outcomes(20, 0)));
    }

    #[test]
    fn rate_limit_burst_trigger() {
        assert!(!rate_limit_burst(10));
        assert!(rate_limit_burst(11));
    }

    #[test]
    fn run_failure_streak_trigger() {
        let failed = |n: usize| vec!["failed".to_string(); n];
        assert!(!run_failure_streak(&failed(4)));
        assert!(run_failure_streak(&failed(5)));
        let mut mixed = failed(5);
        mixed[2] = "idle".into();
        assert!(!run_failure_streak(&mixed));
    }

    #[test]
    fn spend_trigger() {
        assert!(!spend_over_cap(8.0, 10.0)); // exactly 80% is not above
        assert!(spend_over_cap(8.01, 10.0));
        assert!(!spend_over_cap(100.0, 0.0)); // cap off
    }

    #[test]
    fn duplicate_outbound_groups() {
        let row = |profile: &str, matched: &str, kind: &str, day: &str| {
            (profile.to_string(), Some(matched.to_string()), kind.to_string(), day.to_string())
        };
        assert_eq!(duplicate_groups(&[row("p", "m", "introduction", "2026-12-09")]), 0);
        assert_eq!(
            duplicate_groups(&[
                row("p", "m", "introduction", "2026-12-09"),
                row("p", "m", "introduction", "2026-12-09"),
            ]),
            1
        );
        // A different day is not a duplicate.
        assert_eq!(
            duplicate_groups(&[
                row("p", "m", "introduction", "2026-12-09"),
                row("p", "m", "introduction", "2026-12-08"),
            ]),
            0
        );
    }

    #[test]
    fn p95_and_floor() {
        let zeros = vec![0i64; 168];
        assert_eq!(p95(&zeros), 0.0);
        assert_eq!(surge_threshold(p95(&zeros)), 5.0);
        // 168 buckets of 2 gives p95 = 2, threshold = 6.
        let twos = vec![2i64; 168];
        assert_eq!(p95(&twos), 2.0);
        assert_eq!(surge_threshold(p95(&twos)), 6.0);
        assert!(!registration_surge(6, &twos));
        assert!(registration_surge(7, &twos));
        // The floor of 5 applies when 3 × p95 is smaller.
        let ones = vec![1i64; 168];
        assert_eq!(surge_threshold(p95(&ones)), 5.0);
        assert!(!registration_surge(5, &ones));
        assert!(registration_surge(6, &ones));
    }
}
