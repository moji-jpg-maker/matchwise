//! Operator actions shared by the admin chat and the HTTP API: status, pause, resume, spend, veto and the digest.
//!
//! Everything here writes audit rows with a fixed actor (`Operator` for a person, `System` for the monitor) and
//! fixed action names. A pause reason is a short slug, never free text, so nothing a person types is stored.

use serde::Serialize;
use sqlx::SqlitePool;

use super::{circuit, spend};
use crate::mm::autonomy_repo::AutonomyRepo;
use crate::mm::repository::{MmRepository, ORG};
use crate::telegram::repo;
use matchmaking_core::autonomy::Actor;

pub const AUTO_PAUSE_KEY: &str = "auto_pause";
pub const REGISTRATION_SUSPENDED_KEY: &str = "registration_suspended_until";

/// Where an operator action came from. Recorded in the audit detail as `<source>:<reason>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    AdminChat,
    AdminApi,
    /// An operator action taken from the staff bot.
    StaffBot,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::AdminChat => "admin_chat",
            Source::AdminApi => "admin_api",
            Source::StaffBot => "staff_bot",
        }
    }
}

/// `^[a-z0-9_]{1,40}$`. Anything else (spaces, punctuation, upper case, long text) is rejected.
pub fn valid_reason(reason: &str) -> bool {
    let bytes = reason.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 40
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

#[derive(Debug, Clone, Serialize)]
pub struct PauseInfo {
    pub by: String,
    pub reason: Option<String>,
    pub until: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RegistrationInfo {
    pub open: bool,
    pub suspended_until: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub level: String,
    pub paused: bool,
    pub pause: Option<PauseInfo>,
    pub ai_gate: String,
    pub circuit: String,
    pub telegram_state: String,
    pub runs_in_progress: i64,
    pub queue_depth: i64,
    pub outbox_pending: i64,
    pub registration: RegistrationInfo,
    pub version: u32,
}

/// The stored automatic pause: `{reason, at, until}`.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct AutoPause {
    pub reason: String,
    pub at: i64,
    pub until: i64,
}

pub async fn auto_pause_meta(pool: &SqlitePool) -> Result<Option<AutoPause>, String> {
    match repo::get_meta(pool, AUTO_PAUSE_KEY).await.map_err(|e| e.to_string())? {
        Some(text) => Ok(serde_json::from_str(&text).ok()),
        None => Ok(None),
    }
}

pub async fn registration_suspended_until(pool: &SqlitePool) -> Result<Option<i64>, String> {
    Ok(repo::get_meta(pool, REGISTRATION_SUSPENDED_KEY)
        .await
        .map_err(|e| e.to_string())?
        .and_then(|v| v.parse::<i64>().ok()))
}

pub async fn status(pool: &SqlitePool, telegram_state: &str) -> Result<Status, String> {
    let policy = AutonomyRepo::load_policy(pool).await.map_err(|e| e.to_string())?;
    let gate = crate::mm::autonomy::ai_gate(pool).await?;
    let now = chrono::Utc::now().timestamp();
    let auto_pause = auto_pause_meta(pool).await?;
    let pause = if policy.paused {
        match auto_pause {
            Some(p) => Some(PauseInfo { by: "system".into(), reason: Some(p.reason), until: Some(p.until) }),
            None => Some(PauseInfo { by: "operator".into(), reason: None, until: None }),
        }
    } else {
        None
    };
    let runs_in_progress: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_runs WHERE org_id=? AND status='running'")
        .bind(ORG)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    let queue_depth: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_work WHERE org_id=?")
        .bind(ORG)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    let outbox_pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_outbox WHERE status='pending'")
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    let suspended_until = registration_suspended_until(pool).await?.filter(|until| *until > now);
    Ok(Status {
        level: format!("{:?}", policy.level),
        paused: policy.paused,
        pause,
        ai_gate: format!("{gate:?}"),
        circuit: circuit::state(pool, now).await.as_str().to_string(),
        telegram_state: telegram_state.to_string(),
        runs_in_progress,
        queue_depth,
        outbox_pending,
        registration: RegistrationInfo { open: registration::configured_open(pool).await?, suspended_until },
        version: policy.version,
    })
}

/// An operator pause clears any automatic pause, so it stays until an operator resumes.
pub async fn pause(pool: &SqlitePool, source: Source, reason: Option<&str>) -> Result<(), String> {
    pause_from(pool, source, reason, None).await
}

/// Like [`pause`], but records the staff chat that ran it (used by the staff bot).
pub async fn pause_from(pool: &SqlitePool, source: Source, reason: Option<&str>, staff_chat_id: Option<i64>) -> Result<(), String> {
    if let Some(reason) = reason {
        if !valid_reason(reason) {
            return Err("reason must match ^[a-z0-9_]{1,40}$".into());
        }
    }
    let mut policy = AutonomyRepo::load_policy(pool).await.map_err(|e| e.to_string())?;
    repo::delete_meta(pool, AUTO_PAUSE_KEY).await.map_err(|e| e.to_string())?;
    if !policy.paused {
        policy.paused = true;
        AutonomyRepo::save_policy(pool, &policy).await?;
    }
    let detail = format!("{}:{}", source.as_str(), reason.unwrap_or("manual"));
    match staff_chat_id {
        Some(chat) => MmRepository::audit_as_staff(pool, Actor::Operator, "agent_paused", "policy", "autonomy", Some(&detail), chat).await,
        None => MmRepository::audit_as(pool, Actor::Operator, "agent_paused", "policy", "autonomy", Some(&detail)).await,
    }
    Ok(())
}

pub async fn resume(pool: &SqlitePool, source: Source) -> Result<(), String> {
    resume_from(pool, source, None).await
}

pub async fn resume_from(pool: &SqlitePool, source: Source, staff_chat_id: Option<i64>) -> Result<(), String> {
    let mut policy = AutonomyRepo::load_policy(pool).await.map_err(|e| e.to_string())?;
    repo::delete_meta(pool, AUTO_PAUSE_KEY).await.map_err(|e| e.to_string())?;
    if policy.paused {
        policy.paused = false;
        AutonomyRepo::save_policy(pool, &policy).await?;
    }
    match staff_chat_id {
        Some(chat) => MmRepository::audit_as_staff(pool, Actor::Operator, "agent_resumed", "policy", "autonomy", Some(source.as_str()), chat).await,
        None => MmRepository::audit_as(pool, Actor::Operator, "agent_resumed", "policy", "autonomy", Some(source.as_str())).await,
    }
    Ok(())
}

/// Automatic pause written by the monitor. Does not overwrite a pause an operator set: the caller checks first.
pub async fn set_auto_pause(pool: &SqlitePool, reason: &str, at: i64, until: i64) -> Result<(), String> {
    let mut policy = AutonomyRepo::load_policy(pool).await.map_err(|e| e.to_string())?;
    if !policy.paused {
        policy.paused = true;
        AutonomyRepo::save_policy(pool, &policy).await?;
    }
    let meta = AutoPause { reason: reason.to_string(), at, until };
    repo::set_meta(pool, AUTO_PAUSE_KEY, &serde_json::to_string(&meta).map_err(|e| e.to_string())?)
        .await
        .map_err(|e| e.to_string())?;
    MmRepository::audit_as(pool, Actor::System, "agent_auto_paused", "policy", "autonomy", Some(reason)).await;
    Ok(())
}

/// Clear an automatic pause and resume. Used when the trigger has cleared or an operator resumed.
pub async fn clear_auto_pause(pool: &SqlitePool) -> Result<(), String> {
    repo::delete_meta(pool, AUTO_PAUSE_KEY).await.map_err(|e| e.to_string())?;
    let mut policy = AutonomyRepo::load_policy(pool).await.map_err(|e| e.to_string())?;
    if policy.paused {
        policy.paused = false;
        AutonomyRepo::save_policy(pool, &policy).await?;
    }
    MmRepository::audit_as(pool, Actor::System, "agent_auto_resumed", "policy", "autonomy", None).await;
    Ok(())
}

pub async fn suspend_registration(pool: &SqlitePool, until: i64) -> Result<(), String> {
    repo::set_meta(pool, REGISTRATION_SUSPENDED_KEY, &until.to_string())
        .await
        .map_err(|e| e.to_string())?;
    MmRepository::audit_as(pool, Actor::System, "registration_suspended", "policy", "registration", None).await;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct Spend {
    pub calls_hour: i64,
    pub calls_day: i64,
    pub limit_hour: u32,
    pub limit_day: u32,
    pub spend_usd_24h: f64,
    pub cap_usd: f64,
    pub ratio: f64,
}

pub async fn spend_report(pool: &SqlitePool) -> Result<Spend, String> {
    let policy = AutonomyRepo::load_policy(pool).await.map_err(|e| e.to_string())?;
    let now = chrono::Utc::now().timestamp();
    let calls_hour: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_model_calls WHERE org_id=? AND started_at>?")
        .bind(ORG)
        .bind(now - 3600)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    let calls_day: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_model_calls WHERE org_id=? AND started_at>?")
        .bind(ORG)
        .bind(now - 86_400)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    let spend_usd_24h = spend::spend_usd_24h(pool, now).await?;
    let cap_usd = spend::cap_usd(pool).await?;
    let ratio = if cap_usd > 0.0 { spend_usd_24h / cap_usd } else { 0.0 };
    Ok(Spend {
        calls_hour,
        calls_day,
        limit_hour: policy.budgets.model_calls_per_hour,
        limit_day: policy.budgets.model_calls_per_day,
        spend_usd_24h,
        cap_usd,
        ratio,
    })
}

/// Cancel a run's scheduled steps. Returns how many were vetoed. The audit detail is `<source>`.
pub async fn veto(pool: &SqlitePool, run_id: i64, source: Source) -> Result<u64, String> {
    veto_from(pool, run_id, source, None).await
}

pub async fn veto_from(pool: &SqlitePool, run_id: i64, source: Source, staff_chat_id: Option<i64>) -> Result<u64, String> {
    let changed = sqlx::query(
        "UPDATE mm_agent_steps SET status='vetoed', decided_by='operator' WHERE run_id=? AND status='scheduled' AND run_id IN (SELECT id FROM mm_agent_runs WHERE org_id=?)",
    )
    .bind(run_id)
    .bind(ORG)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?
    .rows_affected();
    match staff_chat_id {
        Some(chat) => MmRepository::audit_as_staff(pool, Actor::Operator, "agent_run_vetoed", "agent_run", &run_id.to_string(), Some(source.as_str()), chat).await,
        None => MmRepository::audit_as(pool, Actor::Operator, "agent_run_vetoed", "agent_run", &run_id.to_string(), Some(source.as_str())).await,
    }
    Ok(changed)
}

pub(crate) struct Digest {
    pub at: chrono::DateTime<chrono::Utc>,
    pub runs: Vec<(String, Option<String>, i64)>,
    pub sent: i64,
    pub failed: i64,
    pub introductions: i64,
    pub outcomes: i64,
    pub calls: i64,
    pub spend_usd: f64,
    pub pauses: Vec<(String, i64)>,
    pub failed_runs: i64,
    pub set_aside: i64,
    pub circuit: &'static str,
    pub intake: crate::intake::repo::IntakeCounts,
    pub intake_calls: i64,
}

pub(crate) async fn digest(pool: &SqlitePool) -> Result<Digest, String> {
    let now = chrono::Utc::now();
    let since = (now - chrono::Duration::hours(24)).to_rfc3339();
    let since_ts = now.timestamp() - 86_400;

    let runs: Vec<(String, Option<String>, i64)> = sqlx::query_as(
        "SELECT status, stop_reason, COUNT(*) FROM mm_agent_runs WHERE org_id=? AND created_at>? GROUP BY status, stop_reason ORDER BY status, stop_reason",
    )
    .bind(ORG)
    .bind(&since)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let sent: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_outbox WHERE status='sent' AND sent_at>?")
        .bind(&since)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    let failed: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_outbox WHERE status='failed' AND created_at>?")
        .bind(&since)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    let introductions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_match_events WHERE to_status='introduction_proposed' AND at>?")
        .bind(&since)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    let outcomes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_audit_log WHERE action='match_outcome' AND at>?")
        .bind(&since)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    let calls: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_model_usage WHERE org_id=? AND at>=?")
        .bind(ORG)
        .bind(since_ts)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    let spend_usd = spend::spend_usd_24h(pool, now.timestamp()).await?;
    let pauses: Vec<(String, i64)> = sqlx::query_as(
        "SELECT action, COUNT(*) FROM mm_audit_log WHERE action IN ('agent_paused','agent_resumed','agent_auto_paused','agent_auto_resumed') AND at>? GROUP BY action ORDER BY action",
    )
    .bind(&since)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let failed_runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_runs WHERE org_id=? AND status='failed' AND created_at>?")
        .bind(ORG)
        .bind(&since)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    let set_aside: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_telegram_updates WHERE state='poison'")
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    let circuit = circuit::state(pool, now.timestamp()).await.as_str();
    let intake = crate::intake::repo::counts(pool).await.unwrap_or_default();
    let intake_calls = crate::intake::repo::calls_today(pool).await.unwrap_or(0);

    Ok(Digest {
        at: now, runs, sent, failed, introductions, outcomes, calls, spend_usd, pauses,
        failed_runs, set_aside, circuit, intake, intake_calls,
    })
}

/// The daily digest at 09:00 UTC. Counts and enum values only.
pub async fn digest_text(pool: &SqlitePool) -> Result<String, String> {
    let Digest {
        runs, sent, failed, introductions, outcomes, calls, spend_usd, pauses,
        failed_runs, set_aside, circuit, intake, intake_calls, ..
    } = digest(pool).await?;
    let runs_text = if runs.is_empty() {
        "none".to_string()
    } else {
        runs.iter()
            .map(|(status, reason, n)| format!("{status}/{} {n}", reason.as_deref().unwrap_or("-")))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let pauses_text = if pauses.is_empty() {
        "none".to_string()
    } else {
        pauses.iter().map(|(action, n)| format!("{action} {n}")).collect::<Vec<_>>().join(", ")
    };
    Ok(format!(
        "Last 24 hours\n\
         Runs: {runs_text}\n\
         Messages sent: {sent}, failed: {failed}\n\
         Introductions proposed: {introductions}\n\
         Outcomes recorded: {outcomes}\n\
         Model calls: {calls}, spend: ${spend_usd:.4}\n\
         Pauses: {pauses_text}\n\
         Open failures: runs {failed_runs}, outbox {failed}, set-aside updates {set_aside}\n\
         Intake: {} queued, {} done, {} failed, {} orphan, {} duplicate; model calls today {intake_calls}\n\
         Circuit: {circuit}"
        , intake.queued, intake.done, intake.failed, intake.orphan, intake.duplicate
    ))
}

// The registration enable flag lives with the Telegram adapter; re-exported here so status has one dependency.
use crate::telegram::registration;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_reason_is_a_short_slug() {
        assert!(valid_reason("maintenance"));
        assert!(valid_reason("spend_cap_80"));
        assert!(valid_reason("a"));
        assert!(valid_reason(&"a".repeat(40)));
        assert!(!valid_reason(""));
        assert!(!valid_reason(&"a".repeat(41)));
        assert!(!valid_reason("Has Space"));
        assert!(!valid_reason("Upper"));
        assert!(!valid_reason("dash-ed"));
        assert!(!valid_reason("free text: please stop"));
    }
}
