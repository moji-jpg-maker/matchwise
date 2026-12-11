//! The ops screens the staff bot shows. Counts and enum values only: no profile text, names or identifiers.
//! Every action is audited by `runtime::ops` with actor `Operator` and the owner's chat id.

use matchmaking_core::Locale;
use sqlx::SqlitePool;

use super::render;
use crate::runtime::ops::{self, Source};

pub async fn status_text(pool: &SqlitePool, locale: Locale, telegram_state: &str) -> Result<String, String> {
    let status = ops::status(pool, telegram_state).await?;
    let suspend = status
        .registration
        .suspended_until
        .map(|until| format!(" (suspended until {until})"))
        .unwrap_or_default();
    Ok(format!(
        "{}\n\
         Level: {}\n\
         Paused: {}\n\
         AI gate: {}\n\
         Circuit: {}\n\
         Telegram: {}\n\
         Runs in progress: {}\n\
         Queue depth: {}\n\
         Outbox pending: {}\n\
         Registration: {}{}",
        render::ops_title(locale),
        render::esc(&status.level),
        status.paused,
        render::esc(&status.ai_gate),
        render::esc(&status.circuit),
        render::esc(telegram_state),
        status.runs_in_progress,
        status.queue_depth,
        status.outbox_pending,
        if status.registration.open { "open" } else { "closed" },
        render::esc(&suspend),
    ))
}

pub async fn pause_text(pool: &SqlitePool, locale: Locale, staff_chat_id: i64) -> Result<String, String> {
    ops::pause_from(pool, Source::StaffBot, None, Some(staff_chat_id)).await?;
    Ok(locale.pick("Paused. No further model calls will start.", "متوقف شد. هیچ فراخوان مدل تازه‌ای آغاز نمی‌شود.").to_string())
}

pub async fn resume_text(pool: &SqlitePool, locale: Locale, staff_chat_id: i64) -> Result<String, String> {
    ops::resume_from(pool, Source::StaffBot, Some(staff_chat_id)).await?;
    Ok(locale.pick("Resumed.", "ادامه یافت.").to_string())
}

pub async fn spend_text(pool: &SqlitePool, locale: Locale) -> Result<String, String> {
    let spend = ops::spend_report(pool).await?;
    Ok(match locale {
        Locale::En => format!(
            "Model calls: {} in the last hour (limit {}), {} in the last 24 hours (limit {}).\nSpend: ${:.4} of ${:.2} cap.",
            spend.calls_hour, spend.limit_hour, spend.calls_day, spend.limit_day, spend.spend_usd_24h, spend.cap_usd
        ),
        Locale::Fa => format!(
            "فراخوان‌های مدل: {} در ساعت گذشته (سقف {})، {} در ۲۴ ساعت گذشته (سقف {}).\nهزینه: ${:.4} از سقف ${:.2}.",
            spend.calls_hour, spend.limit_hour, spend.calls_day, spend.limit_day, spend.spend_usd_24h, spend.cap_usd
        ),
    })
}

pub async fn digest_text(pool: &SqlitePool, locale: Locale) -> Result<String, String> {
    let text = ops::digest_text(pool).await?;
    // The digest is generated in English; it is counts and enum values only, safe to send as is.
    let _ = locale;
    Ok(render::esc(&text))
}

pub async fn veto_text(pool: &SqlitePool, locale: Locale, staff_chat_id: i64, arg: &str) -> Result<String, String> {
    let run_id: i64 = arg.trim().parse().map_err(|_| render::veto_usage(locale))?;
    let changed = ops::veto_from(pool, run_id, Source::StaffBot, Some(staff_chat_id)).await?;
    Ok(match locale {
        Locale::En => format!("Vetoed {changed} scheduled step(s) of run {run_id}."),
        Locale::Fa => format!("{} گام زمان‌بندی‌شده از اجرای {} لغو شد.", changed, run_id),
    })
}

/// A non-deep doctor summary: config, database and disk, one line each.
pub async fn doctor_text(locale: Locale) -> Result<String, String> {
    let options = crate::runtime::doctor::DoctorOptions::default();
    let report = crate::runtime::doctor::run(&options).await;
    let mut out = render::doctor_title(locale);
    for check in &report.checks {
        if matches!(check.name, "config" | "database" | "disk" | "settings") {
            out.push_str(&format!("\n{} — {}", render::esc(check.name), check.status.label()));
        }
    }
    Ok(out)
}
