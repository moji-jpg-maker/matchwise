//! The one receipt message the staff bot keeps per live bundle, edited in place as the bundle moves from collecting
//! to queued to created (or failed). Counts and fixed words only: a name is shown only once the profile exists.

use matchmaking_core::Locale;

use super::document::BatchReport;
use super::repo::{IntakeCounts, QueueRow};
use crate::telegram::api::TelegramApi;
use crate::telegram::types::{button, Keyboard};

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

pub fn queued_text(locale: Locale) -> String {
    locale
        .pick(
            "📥 Queued to build the profile. This message updates when it is ready.",
            "📥 در صف ساخت پروفایل. وقتی آماده شد همین پیام به‌روز می‌شود.",
        )
        .to_string()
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

/// The text for a row that just closed: the orphan explanation when it has no text, otherwise the queued receipt.
pub fn closed_text(locale: Locale, row: &QueueRow) -> String {
    if row.status == "orphan" {
        orphan_text(locale)
    } else {
        queued_text(locale)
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

/// A failure receipt. While attempts remain it says it will retry; after the last one it points at the Retry button.
pub fn failed_text(locale: Locale, reason: &str, final_attempt: bool) -> String {
    match (locale, final_attempt) {
        (Locale::En, false) => format!("⚠️ Intake failed: {}. It will be tried again.", esc(reason)),
        (Locale::En, true) => format!("⚠️ Intake failed: {}. Try again from Intake › Retry.", esc(reason)),
        (Locale::Fa, false) => format!("⚠️ ورود ناموفق: {}. دوباره تلاش می‌شود.", esc(reason)),
        (Locale::Fa, true) => format!("⚠️ ورود ناموفق: {}. از «ورودی‌ها › تلاش دوباره» امتحان کنید.", esc(reason)),
    }
}

/// Either the first report of an upload or the running counts the worker recomputes as rows finish.
pub enum BatchView<'a> {
    Report(&'a BatchReport),
    Counts(&'a IntakeCounts),
}

/// The one summary message for a document batch: queued, skipped, dropped and truncated, then how many are done and
/// failed. Numbers only, never a person's text.
pub fn batch_text(locale: Locale, view: BatchView<'_>) -> String {
    let (queued, skipped, dropped, truncated, done, failed) = match view {
        BatchView::Report(report) => (
            report.queued as i64,
            report.skipped as i64,
            report.dropped as i64,
            report.truncated as i64,
            0,
            0,
        ),
        BatchView::Counts(counts) => (counts.queued, 0, 0, 0, counts.done, counts.failed),
    };
    let mut lines = Vec::new();
    match locale {
        Locale::En => {
            lines.push(format!("📄 Batch queued: {queued} new, {skipped} already seen, {dropped} empty, {truncated} truncated."));
            lines.push(format!("✅ Done: {done} · ⚠️ Failed: {failed}"));
            lines.push("Processing waits while ops is paused or the AI gate is closed.".to_string());
        }
        Locale::Fa => {
            lines.push(format!(
                "📄 دسته در صف: {queued} تازه، {skipped} قبلاً دیده‌شده، {dropped} خالی، {truncated} کوتاه‌شده."
            ));
            lines.push(format!("✅ انجام‌شده: {done} · ⚠️ ناموفق: {failed}"));
            lines.push("پردازش تا زمانی که عملیات متوقف است یا دروازهٔ هوش مصنوعی بسته است متوقف می‌ماند.".to_string());
        }
    }
    lines.join("\n")
}

/// Edit a receipt in place, best effort. A missing message is not an error worth failing the worker over.
pub async fn edit(api: &dyn TelegramApi, chat_id: i64, message_id: i64, text: &str, keyboard: Option<&Keyboard>) {
    if let Err(error) = api.edit_message_text(chat_id, message_id, text, keyboard).await {
        log::debug!("could not edit an intake receipt: {error}");
    }
}
