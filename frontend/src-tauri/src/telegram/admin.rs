//! Operator commands from the admin chat. They are accepted only from `admin_chat_id`, never reach the candidate
//! engine, change nothing but the pause flag and scheduled steps, and answer with counts only: no profile text,
//! names, scores or identifiers. The action logic itself lives in `runtime::ops`, shared with the HTTP API.

use super::engine::parse_command;
use super::render::esc;
use super::types::{Reply, Update};
use super::worker::Ctx;
use crate::runtime::ops::{self, Source};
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
        "status" => {
            let state = ctx.state.lock().map(|s| s.as_str()).unwrap_or("unknown").to_string();
            let status = ops::status(pool, &state).await?;
            Ok(format!(
                "Level: {}\nPaused: {}\nAI gate: {}\nCircuit: {}\nTelegram: {}\nRuns in progress: {}\nQueue depth: {}\nOutbox pending: {}\nRegistration: {}{}",
                status.level,
                status.paused,
                status.ai_gate,
                status.circuit,
                status.telegram_state,
                status.runs_in_progress,
                status.queue_depth,
                status.outbox_pending,
                if status.registration.open { "open" } else { "closed" },
                status
                    .registration
                    .suspended_until
                    .map(|until| format!(" (suspended until {until})"))
                    .unwrap_or_default()
            ))
        }
        "pause" => {
            ops::pause(pool, Source::AdminChat, None).await?;
            Ok("Paused. No further model calls will start.".into())
        }
        "resume" => {
            ops::resume(pool, Source::AdminChat).await?;
            Ok("Resumed.".into())
        }
        "spend" => {
            let spend = ops::spend_report(pool).await?;
            Ok(format!(
                "Model calls: {} in the last hour (limit {}), {} in the last 24 hours (limit {}).\nSpend: ${:.4} of ${:.2} cap.",
                spend.calls_hour, spend.limit_hour, spend.calls_day, spend.limit_day, spend.spend_usd_24h, spend.cap_usd
            ))
        }
        "digest" => ops::digest_text(pool).await,
        "veto" => {
            let run_id: i64 = arg.trim().parse().map_err(|_| "usage: /veto <run_id>".to_string())?;
            let changed = ops::veto(pool, run_id, Source::AdminChat).await?;
            Ok(format!("Vetoed {changed} scheduled step(s) of run {run_id}."))
        }
        _ => Err("unknown command".into()),
    }
}
