//! Operator commands from the admin chat. They are accepted only from `admin_chat_id`, never reach the candidate
//! engine, change nothing but the pause flag and scheduled steps, and answer with counts only: no profile text,
//! names, scores or identifiers. The action logic itself lives in `runtime::ops`, shared with the HTTP API.

use super::engine::parse_command;
use super::render::esc;
use super::types::{Reply, Update};
use super::worker::Ctx;
use crate::runtime::ops::{self, Source};
use chrono::{DateTime, Utc};
use matchmaking_core::Locale;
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
    if !matches!(cmd.as_str(), "start" | "help" | "ops") {
        // Bare commands belong to the candidate surface; only `/ops ...` is an operator command.
        return None;
    }
    let loc = crate::staff::state::locale(pool, from.id).await.unwrap_or(Locale::Fa);
    let mut parts = arg.split_whitespace();
    let sub = parts.next().unwrap_or("");
    let rest = parts.collect::<Vec<_>>().join(" ");
    if cmd != "ops" || !COMMANDS.contains(&sub) {
        return Some(vec![Reply::text(ctx.admin_chat_id, admin_welcome(loc, cmd == "ops" && !sub.is_empty()))]);
    }
    let text = match run(pool, ctx, loc, sub, &rest).await {
        Ok(text) => text,
        Err(error) => {
            let reference = super::user_error::reference_id(update.update_id);
            let command = format!("/ops {sub}");
            let detail = match error {
                OpsError::VetoUsage => loc.pick("Enter a numeric run ID: /ops veto <run_id>", "شناسهٔ عددی اجرا را وارد کنید: /ops veto <run_id>"),
                OpsError::Execution(error) => {
                    crate::runtime::metrics::inc_telegram_user_error("operator");
                    log::error!("Operator command {command} failed (ref {reference}): {error}");
                    loc.pick("Check the server logs for this reference.", "این کد پیگیری را در گزارش‌های سرور جست‌وجو کنید.")
                }
            };
            let summary = match loc {
                Locale::En => format!("Couldn’t run {command}. Ref {reference}"),
                Locale::Fa => format!("فرمان {command} اجرا نشد. کد پیگیری: {reference}"),
            };
            format!("{}\n<code>{}</code>", esc(&summary), esc(detail))
        }
    };
    Some(vec![Reply::text(ctx.admin_chat_id, text)])
}

fn admin_welcome(loc: Locale, unknown: bool) -> String {
    let title = if unknown {
        loc.pick("Command not recognized. Choose a command below.", "فرمان شناخته نشد. یکی از فرمان‌های زیر را انتخاب کنید.")
    } else {
        loc.pick("Operator chat", "گفتگوی اپراتور")
    };
    let hint = loc.pick(
        "When the staff bot is available, use its /ops buttons to manage operations.",
        "اگر ربات کارکنان فعال است، برای مدیریت عملیات از دکمه‌های بخش /ops استفاده کنید.",
    );
    let mut text = format!("<b>{title}</b>\n{hint}\n");
    for (command, en, fa) in [
        ("status", "Check system status", "وضعیت سامانه را ببینید"),
        ("pause", "Stop new model calls", "فراخوان‌های جدید مدل را متوقف کنید"),
        ("resume", "Allow new model calls", "فراخوان‌های جدید مدل را از سر بگیرید"),
        ("spend", "Check usage and budget", "مصرف و بودجه را ببینید"),
        ("digest", "Review the last 24 hours", "گزارش ۲۴ ساعت گذشته را ببینید"),
        ("veto <run_id>", "Cancel scheduled steps for a run", "گام‌های زمان‌بندی‌شدهٔ یک اجرا را لغو کنید"),
    ] {
        text.push_str(&format!("\n<code>/ops {}</code>\n{}", esc(command), loc.pick(en, fa)));
    }
    text
}

enum OpsError {
    VetoUsage,
    Execution(String),
}

impl From<String> for OpsError {
    fn from(error: String) -> Self {
        Self::Execution(error)
    }
}

fn state_label(loc: Locale, value: &str) -> String {
    if loc == Locale::En {
        return esc(value);
    }
    match value {
        "L0Manual" => "دستی",
        "L1Assisted" => "با کمک دستیار",
        "L2Supervised" => "با نظارت",
        "L3Delegated" => "واگذارشده",
        "L4Autonomous" => "خودکار",
        "Open" | "open" => "باز",
        "Closed" | "closed" => "بسته",
        "NeedsConsent" => "به رضایت نیاز دارد",
        "half_open" => "نیمه‌باز",
        "stopped" => "متوقف",
        "starting" => "در حال راه‌اندازی",
        "running" => "فعال",
        "backoff" => "در انتظار تلاش دوباره",
        "fatal" => "خطای جدی",
        _ => "نامشخص",
    }.into()
}

fn timestamp(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

async fn run(pool: &SqlitePool, ctx: &Ctx, loc: Locale, cmd: &str, arg: &str) -> Result<String, OpsError> {
    let (text, at) = match cmd {
        "status" => {
            let state = ctx.state.lock().map(|s| s.as_str()).unwrap_or("unknown").to_string();
            let status = ops::status(pool, &state).await?;
            let mut text = format!(
                "{}: {}\n{}: {}\n{}: {}\n\n{}: {}\n{}: {}\n{}: {}\n{}: {}\n{}: {}\n{}: {}",
                loc.pick("Runs in progress", "اجراهای در جریان"), status.runs_in_progress,
                loc.pick("Queue depth", "کارهای در صف"), status.queue_depth,
                loc.pick("Outbox pending", "پیام‌های در انتظار ارسال"), status.outbox_pending,
                loc.pick("Level", "سطح خودکارسازی"), state_label(loc, &status.level),
                loc.pick("Paused", "توقف فراخوان‌ها"), if status.paused { loc.pick("Yes", "بله") } else { loc.pick("No", "خیر") },
                loc.pick("AI gate", "مجوز هوش مصنوعی"), state_label(loc, &status.ai_gate),
                loc.pick("Circuit", "مدار محافظ"), state_label(loc, &status.circuit),
                loc.pick("Telegram", "تلگرام"), state_label(loc, &status.telegram_state),
                loc.pick("Registration", "ثبت‌نام"), state_label(loc, if status.registration.open { "open" } else { "closed" }),
            );
            if let Some(until) = status.registration.suspended_until.and_then(|seconds| DateTime::from_timestamp(seconds, 0)) {
                text.push_str(&format!("\n{}: <code>{}</code>", loc.pick("Registration suspended until", "ثبت‌نام متوقف است تا"), timestamp(until)));
            }
            (text, Utc::now())
        }
        "pause" => {
            ops::pause(pool, Source::AdminChat, None).await?;
            (loc.pick("Paused. No new model calls will start.", "فراخوان مدل متوقف شد. فراخوان تازه‌ای آغاز نمی‌شود.").into(), Utc::now())
        }
        "resume" => {
            ops::resume(pool, Source::AdminChat).await?;
            (loc.pick("New model calls can start again.", "فراخوان‌های جدید مدل دوباره مجاز است.").into(), Utc::now())
        }
        "spend" => {
            let spend = ops::spend_report(pool).await?;
            (format!(
                "{}: {} / {}\n{}: {} / {}\n{}: ${:.4} / ${:.2}",
                loc.pick("Model calls in the last hour (used / limit)", "فراخوان مدل در ساعت گذشته (مصرف / سقف)"), spend.calls_hour, spend.limit_hour,
                loc.pick("Model calls in the last 24 hours (used / limit)", "فراخوان مدل در ۲۴ ساعت گذشته (مصرف / سقف)"), spend.calls_day, spend.limit_day,
                loc.pick("Spend in the last 24 hours (used / cap)", "هزینه در ۲۴ ساعت گذشته (مصرف / سقف)"), spend.spend_usd_24h, spend.cap_usd,
            ), Utc::now())
        }
        "digest" => {
            let digest = ops::digest(pool).await?;
            (digest_text(loc, &digest), digest.at)
        }
        "veto" => {
            let run_id: i64 = arg.parse().map_err(|_| OpsError::VetoUsage)?;
            let changed = ops::veto(pool, run_id, Source::AdminChat).await?;
            (format!("{}: {changed}", loc.pick("Scheduled steps canceled", "گام‌های زمان‌بندی‌شدهٔ لغوشده")), Utc::now())
        }
        _ => unreachable!("operator command was validated"),
    };
    Ok(format!("{text}\n\n{}: <code>{}</code>", loc.pick("Recorded at", "زمان ثبت"), timestamp(at)))
}

fn digest_text(loc: Locale, digest: &ops::Digest) -> String {
    let lines = [
        ("Runs", "اجراها", digest.runs.iter().map(|(_, _, count)| count).sum()),
        ("Failed runs", "اجراهای ناموفق", digest.failed_runs),
        ("Messages sent", "پیام‌های ارسال‌شده", digest.sent),
        ("Messages failed", "پیام‌های ارسال‌نشده", digest.failed),
        ("Introductions proposed", "معرفی‌های پیشنهادی", digest.introductions),
        ("Outcomes recorded", "نتیجه‌های ثبت‌شده", digest.outcomes),
        ("Model calls", "فراخوان‌های مدل", digest.calls),
        ("Updates set aside (total)", "به‌روزرسانی‌های کنارگذاشته‌شده (کل)", digest.set_aside),
        ("Intake queued", "درخواست‌های پذیرش در صف", digest.intake.queued),
        ("Intake completed", "درخواست‌های پذیرش تکمیل‌شده", digest.intake.done),
        ("Intake failed", "درخواست‌های پذیرش ناموفق", digest.intake.failed),
        ("Intake unlinked", "درخواست‌های پذیرش بدون پیوند", digest.intake.orphan),
        ("Intake duplicates", "درخواست‌های پذیرش تکراری", digest.intake.duplicate),
        ("Intake model calls today (UTC)", "فراخوان مدل برای پذیرش، امروز به وقت جهانی", digest.intake_calls),
    ];
    let mut text = format!("<b>{}</b>", loc.pick("Last 24 hours", "۲۴ ساعت گذشته"));
    for (en, fa, count) in lines {
        text.push_str(&format!("\n{}: {count}", loc.pick(en, fa)));
    }
    for (action, en, fa) in [
        ("agent_paused", "Manual pauses", "توقف‌های دستی"),
        ("agent_resumed", "Manual resumes", "ازسرگیری‌های دستی"),
        ("agent_auto_paused", "Automatic pauses", "توقف‌های خودکار"),
        ("agent_auto_resumed", "Automatic resumes", "ازسرگیری‌های خودکار"),
    ] {
        let count = digest.pauses.iter().find(|(key, _)| key == action).map_or(0, |(_, count)| *count);
        text.push_str(&format!("\n{}: {count}", loc.pick(en, fa)));
    }
    text.push_str(&format!(
        "\n{}: ${:.4}\n{}: {}",
        loc.pick("Model spend", "هزینهٔ مدل"), digest.spend_usd,
        loc.pick("Circuit", "مدار محافظ"), state_label(loc, digest.circuit),
    ));
    text
}
