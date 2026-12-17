//! The one receipt message the staff bot keeps per live bundle, edited in place as the bundle moves from collecting
//! to queued to created (or failed). Counts and fixed words only: a name is shown only once the profile exists.

use matchmaking_core::{localize_digits, Locale};

use super::document::BatchReport;
use super::repo::{IntakeCounts, QueueRow};
use crate::telegram::api::TelegramApi;
use crate::telegram::types::{button, Keyboard};
use crate::staff::render::{failure, Failure};

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The collecting receipt. With text, the bundle will be saved after a quiet pause; photos alone are only waiting
/// for the introduction text and will not be saved without it.
pub fn collecting_text(locale: Locale, photos: usize, has_text: bool) -> String {
    match locale {
        Locale::En => {
            let plural = if photos == 1 { "" } else { "s" };
            if has_text {
                format!("⏳ Collecting… ({photos} photo{plural}). Send more photos or text; it will be saved after a few seconds of quiet.")
            } else {
                format!("⏳ {photos} photo{plural} received — waiting for the introduction text. Without text, this photo will not be saved.")
            }
        }
        Locale::Fa => {
            if has_text {
                format!("⏳ در حال جمع‌آوری… ({photos} عکس). عکس یا متن بیشتری بفرستید؛ پس از چند ثانیه مکث ثبت می‌شود.")
            } else {
                format!("⏳ {photos} عکس دریافت شد — منتظر متن معرفی. بدون متن این عکس ذخیره نمی‌شود.")
            }
        }
    }
}

pub fn queued_text(locale: Locale, position: Option<i64>) -> String {
    match (locale, position.filter(|n| *n >= 1)) {
        (Locale::En, Some(n)) => format!("📥 Queued to build the profile — #{n} in line. This message updates when it is ready."),
        (Locale::En, None) => "📥 Queued to build the profile. This message updates when it is ready.".to_string(),
        (Locale::Fa, Some(n)) => format!(
            "📥 در صف ساخت پروفایل — نوبت {}. وقتی آماده شد همین پیام به‌روز می‌شود.",
            localize_digits(locale, &n.to_string())
        ),
        (Locale::Fa, None) => "📥 در صف ساخت پروفایل. وقتی آماده شد همین پیام به‌روز می‌شود.".to_string(),
    }
}

/// A photo-only bundle that was closed without text: nothing was saved, and the receipt says what to do instead.
pub fn orphan_text(locale: Locale) -> String {
    locale
        .pick(
            "⚠️ This photo was not saved: it arrived without text, so there is no way to tell which profile it belongs to. For an existing profile: find the profile › Photos › Add photo. For a new profile: send the photo again together with the introduction text.",
            "⚠️ این عکس ذخیره نشد: متنی همراهش نبود، پس معلوم نیست مال کدام پروفایل است. برای پروفایل موجود: پروفایل را پیدا کنید › عکس‌ها › افزودن عکس. برای پروفایل تازه: عکس را همراه متن معرفی دوباره بفرستید.",
        )
        .to_string()
}

pub async fn render(
    pool: &sqlx::SqlitePool, row: &QueueRow, locale: Locale, max: i64, held: Option<&str>,
) -> (String, Option<Keyboard>, bool) {
    use crate::mm::{repository::MmRepository, photo_repo::PhotoRepo};
    use super::repo;
    let attempt = localized(locale, row.attempts);
    let reason = || failure(locale, Failure::classify(row.error.as_deref().unwrap_or("")));
    let (text, keyboard, final_) = match row.status.as_str() {
        "collecting" => (collecting_text(locale, row.photos.len(), !row.text.trim().is_empty()), None, false),
        "queued" if row.error.as_deref() == Some("restart_resume") =>
            (locale.pick("🔁 Resuming after restart…", "🔁 ادامه پس از راه‌اندازی دوباره…").into(), None, false),
        "queued" if row.next_attempt_at > 0 => {
            let next = localized(locale, row.attempts + 1);
            let secs = localized(locale, (row.next_attempt_at - chrono::Utc::now().timestamp()).max(0));
            let reason = reason();
            let text = match locale {
                Locale::En => format!("⚠️ Attempt {attempt} failed: {reason}\n🔁 Attempt {next} in about {secs} seconds."),
                Locale::Fa => format!("⚠️ تلاش {attempt} ناموفق بود: {reason}\n🔁 تلاش {next} حدود {secs} ثانیه دیگر."),
            };
            (text, None, false)
        }
        "queued" => (match held {
            Some(reason) => held_text(locale, reason),
            None => queued_text(locale, repo::queue_position(pool, row).await.ok()),
        }, None, false),
        "processing" => {
            let mut text = locale.pick("⚙️ Building the profile…", "⚙️ در حال ساخت پروفایل…").to_string();
            if row.attempts > 1 {
                text.push_str(&format!(" ({attempt} {} {})", locale.pick("of", "از"), localized(locale, max)));
            }
            (text, None, false)
        }
        "failed" => {
            let reason = reason();
            let text = match locale {
                Locale::En => format!("⚠️ Intake failed after {attempt} attempt(s): {reason}"),
                Locale::Fa => format!("⚠️ ساخت پس از {attempt} تلاش ناموفق بود: {reason}"),
            };
            (text, Some(vec![vec![button(locale.pick("🔄 Try again", "🔄 تلاش دوباره"), format!("in:rr:{}", row.id))]]), true)
        }
        "duplicate" => {
            let profile: Option<String> = sqlx::query_scalar(
                "SELECT profile_id FROM mm_intake_queue WHERE org_id=? AND text_hash=? AND status='done' AND profile_id IS NOT NULL ORDER BY id LIMIT 1"
            ).bind(crate::mm::repository::ORG).bind(&row.text_hash).fetch_optional(pool).await.ok().flatten();
            let keyboard = profile.map(|id| vec![vec![button(locale.pick("Open", "باز کردن"), format!("pr:open:{id}"))]]);
            (locale.pick("Already received; nothing was rebuilt.", "قبلاً دریافت شده؛ چیزی دوباره ساخته نشد.").into(), keyboard, true)
        }
        "done" => {
            if let Some(id) = &row.profile_id {
                if let Ok(Some(stored)) = MmRepository::get_profile(pool, id).await {
                    let name = match stored.profile.get("full_name") {
                        Some(matchmaking_core::Value::Text(name)) => name.as_str(),
                        _ => "",
                    };
                    let saved = PhotoRepo::list(pool, id).await.map(|photos| photos.len()).unwrap_or(0);
                    let duplicate = repo::flags_for_profile(pool, id).await.is_ok_and(|flags| !flags.is_empty());
                    let (mut text, kb) = created_text(locale, id, name, stored.profile.fields.len(), row.photos.len(), saved, duplicate);
                    if matchmaking_core::gender_of(&stored.profile).is_none() {
                        text.push_str(locale.pick("\n⚠ Gender unknown — matching is unavailable until it is set.", "\n⚠ جنسیت نامشخص — تا تعیین آن تطبیق داده نمی‌شود"));
                    }
                    return (text, Some(kb), true);
                }
            }
            (locale.pick("Profile built.", "پروفایل ساخته شد.").into(), None, true)
        }
        "orphan" => (orphan_text(locale), closed_keyboard(locale, row), true),
        "cancelled" if row.error.as_deref() == Some("profile_deleted") =>
            (locale.pick("🗑 Profile deleted; building stopped", "🗑 پروفایل حذف شد؛ ساخت متوقف شد").into(), None, true),
        _ => (locale.pick("Intake cancelled.", "ساخت لغو شد.").into(), None, true),
    };
    (text, keyboard, final_)
}

pub async fn reply(pool: &sqlx::SqlitePool, row: &QueueRow, chat_id: i64, locale: Locale) -> crate::telegram::types::Reply {
    let (text, keyboard, final_) = render(pool, row, locale, 3, None).await;
    crate::telegram::types::Reply::Receipt { chat_id, queue_id: row.id, message_id: row.receipt_message_id, text, keyboard, final_ }
}

/// The text for a row that just closed: the orphan explanation when it has no text, otherwise the queued receipt,
/// which names the row's place in line when `position` is known.
pub fn closed_text(locale: Locale, row: &QueueRow, position: Option<i64>) -> String {
    if row.status == "orphan" {
        orphan_text(locale)
    } else {
        queued_text(locale, position)
    }
}

/// The button a closed orphan receipt carries so the matchmaker can open the profile search.
pub fn closed_keyboard(locale: Locale, row: &QueueRow) -> Option<Keyboard> {
    if row.status == "orphan" {
        Some(vec![vec![button(locale.pick("Find profile", "پیدا کردن پروفایل"), "pr:find:0")]])
    } else {
        None
    }
}

/// The created receipt: the name, how many fields and photos, a duplicate warning when one was flagged, and an
/// Open button that jumps to the profile card.
pub fn created_text(
    locale: Locale,
    profile_id: &str,
    name: &str,
    fields: usize,
    received_photos: usize,
    saved_photos: usize,
    duplicate: bool,
) -> (String, Keyboard) {
    let name = if name.trim().is_empty() {
        locale.pick("Unnamed", "بی‌نام").to_string()
    } else {
        esc(name)
    };
    let warn = if duplicate {
        match locale {
            Locale::En => "\n⚠️ A phone number matches another profile",
            Locale::Fa => "\n⚠️ شمارهٔ تلفن با پروفایل دیگری یکسان است",
        }
    } else {
        ""
    };
    let missing = received_photos.saturating_sub(saved_photos);
    let photo_warn = if missing > 0 {
        match locale {
            Locale::En => format!(
                "\n⚠️ {missing} photo{} were not saved; send {} again from Photos on the card",
                if missing == 1 { "" } else { "s" },
                if missing == 1 { "it" } else { "them" }
            ),
            Locale::Fa => format!("\n⚠️ {missing} عکس ذخیره نشد؛ از «عکس‌ها» روی کارت دوباره بفرستید"),
        }
    } else {
        String::new()
    };
    let text = match locale {
        Locale::En => format!("✅ Created: {name} — {fields} fields, {saved_photos} photos{warn}{photo_warn}"),
        Locale::Fa => format!("✅ ساخته شد: {name} — {fields} فیلد، {saved_photos} عکس{warn}{photo_warn}"),
    };
    let open = button(locale.pick("Open", "باز کردن"), format!("pr:open:{profile_id}"));
    (text, vec![vec![open]])
}

/// A failure receipt. The reason is a plain-language category; the raw error goes only to the logs and the row.
/// While attempts remain it says it will retry; after the last one it offers a Retry button.
pub fn failed_text(locale: Locale, category: Failure, final_attempt: bool) -> String {
    let reason = failure(locale, category);
    match (locale, final_attempt) {
        (Locale::En, false) => format!("⚠️ Intake failed: {reason} It will be tried again."),
        (Locale::En, true) => format!("⚠️ Intake failed: {reason} Try again from Intake › Retry."),
        (Locale::Fa, false) => format!("⚠️ ورود ناموفق: {reason} دوباره تلاش می‌شود."),
        (Locale::Fa, true) => format!("⚠️ ورود ناموفق: {reason} از «ورودی‌ها › تلاش دوباره» امتحان کنید."),
    }
}

/// Either the first report of an upload or the running counts the worker recomputes as rows finish.
pub enum BatchView<'a> {
    Report(&'a BatchReport),
    Counts(&'a IntakeCounts),
}

/// The short handles a batch summary's buttons carry, so callback data stays under Telegram's 64-byte limit.
#[derive(Debug, Clone, Default)]
pub struct BatchHandles {
    pub cancel: Option<String>,
    pub resume: Option<String>,
    pub retry: Option<String>,
}

fn localized(locale: Locale, n: i64) -> String {
    localize_digits(locale, &n.to_string())
}

/// A ten-cell bar plus the counts it stands for. Only used when the total is known and rows finish independently.
fn progress_bar(locale: Locale, done: i64, total: i64) -> String {
    let total = total.max(1);
    let cells = 10usize;
    let filled = (((done.max(0) as f64) / (total as f64)) * cells as f64).round() as usize;
    let filled = filled.min(cells);
    let bar = format!("{}{}", "▓".repeat(filled), "░".repeat(cells - filled));
    let percent = (((done.max(0) as f64) / (total as f64)) * 100.0).round() as i64;
    format!("{bar} {} of {} ({}%)", localized(locale, done), localized(locale, total), localized(locale, percent))
}

/// The one summary message for a document batch: queued, skipped, dropped and truncated, then how many are done and
/// failed. The waiting line shows only when processing is actually held (`held`), and a batch with nothing left
/// open ends with a finished line. Numbers only, never a person's text.
pub fn batch_text(locale: Locale, view: BatchView<'_>, held: bool) -> String {
    let (queued, skipped, dropped, truncated, done, failed, cancelled, open, total) = match view {
        BatchView::Report(report) => (
            report.queued as i64,
            report.skipped as i64,
            report.dropped as i64,
            report.truncated as i64,
            0,
            0,
            0,
            report.queued as i64,
            report.queued as i64,
        ),
        BatchView::Counts(counts) => (
            counts.queued,
            counts.duplicate,
            0,
            0,
            counts.done,
            counts.failed,
            counts.cancelled,
            counts.total_open(),
            counts.total(),
        ),
    };
    let finished = open == 0 && (done + failed > 0);
    let stopped = open == 0 && cancelled > 0 && done + failed == 0;
    let settled = done + failed + cancelled + skipped;
    let mut lines = Vec::new();
    match locale {
        Locale::En => {
            lines.push(format!("📄 Batch queued: {queued} new, {skipped} already seen, {dropped} empty, {truncated} truncated."));
            if stopped {
                lines.push(format!("⏹ Stopped. {done} profiles created; {cancelled} not processed."));
            } else if finished {
                lines.push(format!("✅ Batch finished: {done} created, {failed} failed."));
            } else {
                lines.push(progress_bar(locale, settled, total));
                lines.push(format!("✅ Done: {done} · ⚠️ Failed: {failed}"));
                if held {
                    lines.push("⏸ Waiting — processing is paused. This message updates when it resumes.".to_string());
                }
            }
        }
        Locale::Fa => {
            lines.push(format!(
                "📄 دسته در صف: {queued} تازه، {skipped} قبلاً دیده‌شده، {dropped} خالی، {truncated} کوتاه‌شده."
            ));
            if stopped {
                lines.push(format!(
                    "⏹ متوقف شد. {} پروفایل ساخته شد؛ {} پردازش نشد.",
                    localized(locale, done),
                    localized(locale, cancelled)
                ));
            } else if finished {
                lines.push(format!("✅ دسته تمام شد: {done} ساخته‌شده، {failed} ناموفق."));
            } else {
                lines.push(progress_bar(locale, settled, total));
                lines.push(format!("✅ انجام‌شده: {done} · ⚠️ ناموفق: {failed}"));
                if held {
                    lines.push("⏸ در انتظار — پردازش متوقف است. با ادامهٔ کار همین پیام به‌روز می‌شود.".to_string());
                }
            }
        }
    }
    lines.join("\n")
}

/// The buttons a batch summary carries: Cancel remaining while rows are open, Resume once they were cancelled,
/// Retry failed when any failed, and a way back to Intake.
pub fn batch_keyboard(locale: Locale, handles: &BatchHandles) -> Option<Keyboard> {
    let mut rows = Vec::new();
    if let Some(token) = &handles.cancel {
        rows.push(vec![button(locale.pick("Cancel remaining", "لغو باقی‌مانده"), format!("in:bcx:{token}"))]);
    }
    if let Some(token) = &handles.resume {
        rows.push(vec![button(locale.pick("Resume", "ادامه"), format!("in:brs:{token}"))]);
    }
    if let Some(token) = &handles.retry {
        rows.push(vec![button(locale.pick("Retry failed", "تلاش دوبارهٔ ناموفق‌ها"), format!("in:brt:{token}"))]);
    }
    rows.push(vec![button(locale.pick("Open intake", "باز کردن ورودی‌ها"), "home:open:intake")]);
    Some(rows)
}

/// Why the intake queue is holding, in plain words. Shown on receipts and summaries once per change of state.
pub fn held_text(locale: Locale, reason: &str) -> String {
    match (locale, reason) {
        (Locale::En, "paused") => "⏸ Waiting — operations are paused by an owner. This message updates when processing resumes.".to_string(),
        (Locale::En, "gate") => "⏸ Waiting — AI is paused by an owner. This message updates when processing resumes.".to_string(),
        (Locale::En, "budget") => "⏸ Waiting — today's AI budget is used up. This message updates when processing resumes.".to_string(),
        (Locale::En, _) => "⏸ Waiting — this message updates when processing resumes.".to_string(),
        (Locale::Fa, "paused") => "⏸ در انتظار — عملیات توسط مدیر متوقف شده است. با ادامهٔ کار همین پیام به‌روز می‌شود.".to_string(),
        (Locale::Fa, "gate") => "⏸ در انتظار — هوش مصنوعی توسط مدیر متوقف شده است. با ادامهٔ کار همین پیام به‌روز می‌شود.".to_string(),
        (Locale::Fa, "budget") => "⏸ در انتظار — سهمیهٔ امروز هوش مصنوعی تمام شده است. با ادامهٔ کار همین پیام به‌روز می‌شود.".to_string(),
        (Locale::Fa, _) => "⏸ در انتظار — با ادامهٔ کار همین پیام به‌روز می‌شود.".to_string(),
    }
}

/// Edit a receipt in place, best effort. A missing message is not an error worth failing the worker over.
pub async fn edit(api: &dyn TelegramApi, chat_id: i64, message_id: i64, text: &str, keyboard: Option<&Keyboard>) {
    if let Err(error) = api.edit_message_text(chat_id, message_id, text, keyboard).await {
        log::debug!("could not edit an intake receipt: {error}");
    }
}
