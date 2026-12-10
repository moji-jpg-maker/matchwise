//! The one receipt message the staff bot keeps per live bundle, edited in place as the bundle moves from collecting
//! to queued to created (or failed). Counts and fixed words only: a name is shown only once the profile exists.

use matchmaking_core::Locale;

use crate::telegram::api::TelegramApi;
use crate::telegram::types::{button, Keyboard};

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

pub fn collecting_text(locale: Locale, photos: usize) -> String {
    match locale {
        Locale::En => format!("⏳ Collecting… ({photos} photo{})", if photos == 1 { "" } else { "s" }),
        Locale::Fa => format!("⏳ در حال جمع‌آوری… ({photos} عکس)"),
    }
}

pub fn queued_text(locale: Locale) -> String {
    locale.pick("📥 Queued for intake", "📥 در صف ورود").to_string()
}

/// The created receipt: the name, how many fields and photos, a duplicate warning when one was flagged, and an
/// Open button that jumps to the profile card.
pub fn created_text(locale: Locale, profile_id: &str, name: &str, fields: usize, photos: usize, duplicate: bool) -> (String, Keyboard) {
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
    let text = match locale {
        Locale::En => format!("✅ Created: {name} — {fields} fields, {photos} photos{warn}"),
        Locale::Fa => format!("✅ ساخته شد: {name} — {fields} فیلد، {photos} عکس{warn}"),
    };
    let open = button(locale.pick("Open", "باز کردن"), format!("pr:open:{profile_id}"));
    (text, vec![vec![open]])
}

pub fn failed_text(locale: Locale, reason: &str) -> String {
    match locale {
        Locale::En => format!("⚠️ Intake failed: {}", esc(reason)),
        Locale::Fa => format!("⚠️ ورود ناموفق: {}", esc(reason)),
    }
}

/// Edit a receipt in place, best effort. A missing message is not an error worth failing the worker over.
pub async fn edit(api: &dyn TelegramApi, chat_id: i64, message_id: i64, text: &str, keyboard: Option<&Keyboard>) {
    if let Err(error) = api.edit_message_text(chat_id, message_id, text, keyboard).await {
        log::debug!("could not edit an intake receipt: {error}");
    }
}
