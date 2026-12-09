//! Operator commands from the admin chat. They are accepted only from `admin_chat_id`, never reach the candidate
//! engine, change nothing but the pause flag and scheduled steps, and answer with counts only: no profile text,
//! names, scores or identifiers.

use super::engine::parse_command;
use super::render::esc;
use super::types::{Reply, Update};
use super::worker::Ctx;
use crate::mm::autonomy_repo::AutonomyRepo;
use crate::mm::repository::{MmRepository, ORG};
use matchmaking_core::autonomy::Actor;
use sqlx::SqlitePool;

const COMMANDS: [&str; 6] = ["status", "pause", "resume", "spend", "digest", "veto"];

/// `Some(replies)` when the update is an operator command from the admin chat; `None` leaves it to the engine.
pub(super) async fn intercept(pool: &SqlitePool, update: &Update, ctx: &Ctx) -> Option<Vec<Reply>> {
    if ctx.admin_chat_id == 0 {
        return None;
    }
    let msg = update.message.as_ref()?;
    if msg.chat.id != ctx.admin_chat_id || msg.chat.kind != "private" {
        return None;
    }
    let from = msg.from.as_ref()?;
    if from.is_bot || from.id != ctx.admin_chat_id {
        return None;
    }
    let (cmd, arg) = parse_command(msg.text.as_deref()?.trim())?;
    if cmd == "start" || cmd == "help" {
        return Some(vec![Reply::text(ctx.admin_chat_id, admin_welcome())]);
    }
    if cmd != "ops" {
        // Bare commands belong to the candidate surface; only `/ops ...` is an operator command.
        return None;
    }
    let mut parts = arg.split_whitespace();
    let sub = parts.next().unwrap_or("");
    let rest = parts.collect::<Vec<_>>().join(" ");
    if !COMMANDS.contains(&sub) {
        return Some(vec![Reply::text(ctx.admin_chat_id, admin_welcome())]);
    }
    let text = match run(pool, ctx, sub, &rest).await {
        Ok(text) => text,
        Err(error) => format!("Failed: {}", esc(&error)),
    };
    Some(vec![Reply::text(ctx.admin_chat_id, text)])
}

fn admin_welcome() -> String {
    "<b>Operator chat</b>\n\
     This chat receives operational alerts and accepts operator commands only. It is not a candidate intake chat.\n\n\
     /ops status - runtime, gate and queue summary\n\
     /ops pause - stop starting new model calls\n\
     /ops resume - allow model calls again\n\
     /ops spend - model-call budget usage\n\
     /ops digest - last 24 hours at a glance\n\
     /ops veto &lt;run_id&gt; - cancel a run's scheduled steps"
        .to_string()
}

async fn run(pool: &SqlitePool, ctx: &Ctx, cmd: &str, arg: &str) -> Result<String, String> {
    match cmd {
        "status" => status_text(pool, ctx).await,
        "pause" => set_paused(pool, true).await,
        "resume" => set_paused(pool, false).await,
        "spend" => spend_text(pool).await,
        "digest" => digest_text(pool).await,
        "veto" => {
            let run_id: i64 = arg.trim().parse().map_err(|_| "usage: /veto <run_id>".to_string())?;
            let changed = sqlx::query(
                "UPDATE mm_agent_steps SET status='vetoed', decided_by='operator' WHERE run_id=? AND status='scheduled' AND run_id IN (SELECT id FROM mm_agent_runs WHERE org_id=?)",
            )
            .bind(run_id)
            .bind(ORG)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?
            .rows_affected();
            MmRepository::audit_as(pool, Actor::Operator, "agent_run_vetoed", "agent_run", &run_id.to_string(), None).await;
            Ok(format!("Vetoed {changed} scheduled step(s) of run {run_id}."))
        }
        _ => Err("unknown command".into()),
    }
}

async fn set_paused(pool: &SqlitePool, paused: bool) -> Result<String, String> {
    let mut policy = AutonomyRepo::load_policy(pool).await.map_err(|e| e.to_string())?;
    if policy.paused == paused {
        return Ok(if paused { "Already paused." } else { "Not paused." }.into());
    }
    policy.paused = paused;
    AutonomyRepo::save_policy(pool, &policy).await?;
    MmRepository::audit_as(pool, Actor::Operator, if paused { "agent_paused" } else { "agent_resumed" }, "policy", "autonomy", Some("admin_chat")).await;
    Ok(if paused { "Paused. No further model calls will start." } else { "Resumed." }.into())
}

async fn count(pool: &SqlitePool, sql: &str, bind: i64) -> Result<i64, String> {
    sqlx::query_scalar(sql).bind(ORG).bind(bind).fetch_one(pool).await.map_err(|e| e.to_string())
}

async fn status_text(pool: &SqlitePool, ctx: &Ctx) -> Result<String, String> {
    let policy = AutonomyRepo::load_policy(pool).await.map_err(|e| e.to_string())?;
    let gate = crate::mm::autonomy::ai_gate(pool).await?;
    let state = ctx.state.lock().map(|s| s.as_str()).unwrap_or("unknown");
    let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_outbox WHERE status='pending'").fetch_one(pool).await.map_err(|e| e.to_string())?;
    let running: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_runs WHERE org_id=? AND status='running'").bind(ORG).fetch_one(pool).await.map_err(|e| e.to_string())?;
    Ok(format!(
        "Level: {:?}\nPaused: {}\nAI gate: {:?}\nTelegram: {}\nRuns in progress: {}\nOutbox pending: {}",
        policy.level, policy.paused, gate, state, running, pending
    ))
}

async fn spend_text(pool: &SqlitePool) -> Result<String, String> {
    let policy = AutonomyRepo::load_policy(pool).await.map_err(|e| e.to_string())?;
    let now = chrono::Utc::now().timestamp();
    let hour = count(pool, "SELECT COUNT(*) FROM mm_agent_model_calls WHERE org_id=? AND started_at>?", now - 3600).await?;
    let day = count(pool, "SELECT COUNT(*) FROM mm_agent_model_calls WHERE org_id=? AND started_at>?", now - 86400).await?;
    Ok(format!("Model calls: {hour} in the last hour (limit {}), {day} in the last 24 hours (limit {}).", policy.budgets.model_calls_per_hour, policy.budgets.model_calls_per_day))
}

pub(crate) async fn digest_text(pool: &SqlitePool) -> Result<String, String> {
    let since = (chrono::Utc::now() - chrono::Duration::hours(24)).to_rfc3339();
    let rows: Vec<(String, i64)> = sqlx::query_as("SELECT status, COUNT(*) FROM mm_agent_runs WHERE org_id=? AND created_at>? GROUP BY status ORDER BY status")
        .bind(ORG)
        .bind(&since)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
    let sent: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_outbox WHERE status='sent' AND sent_at>?").bind(&since).fetch_one(pool).await.map_err(|e| e.to_string())?;
    let failed: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_outbox WHERE status='failed' AND created_at>?").bind(&since).fetch_one(pool).await.map_err(|e| e.to_string())?;
    let calls = count(pool, "SELECT COUNT(*) FROM mm_agent_model_calls WHERE org_id=? AND started_at>?", chrono::Utc::now().timestamp() - 86400).await?;
    let runs = if rows.is_empty() { "none".to_string() } else { rows.iter().map(|(s, n)| format!("{s} {n}")).collect::<Vec<_>>().join(", ") };
    Ok(format!("Last 24 hours\nRuns: {runs}\nModel calls: {calls}\nMessages sent: {sent}\nMessages failed: {failed}"))
}
