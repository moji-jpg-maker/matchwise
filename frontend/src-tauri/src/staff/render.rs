//! Staff bot texts, rendered in the operator's language. Everything user-supplied goes through [`esc`]; nothing
//! here carries profile text, names, scores or identifiers.

use matchmaking_core::Locale;

use crate::telegram::types::{button, Reply};

use super::access::Area;

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn pick(locale: Locale, en: &'static str, fa: &'static str) -> String {
    locale.pick(en, fa).to_string()
}

pub fn home_title(locale: Locale) -> String {
    match locale {
        Locale::En => "<b>Matchwise staff</b>\nPick an area.".to_string(),
        Locale::Fa => "<b>پرسنل مچ‌وایز</b>\nیک بخش را انتخاب کنید.".to_string(),
    }
}

/// The button label for one area.
pub fn area_label(locale: Locale, area: Area) -> String {
    match (locale, area) {
        (Locale::En, Area::Profiles) => "Profiles",
        (Locale::En, Area::Intake) => "Intake",
        (Locale::En, Area::Matches) => "Matches",
        (Locale::En, Area::Inbox) => "Inbox",
        (Locale::En, Area::Agent) => "Agent",
        (Locale::En, Area::Settings) => "Settings",
        (Locale::En, Area::Ops) => "Ops",
        (Locale::Fa, Area::Profiles) => "پروفایل‌ها",
        (Locale::Fa, Area::Intake) => "ورودی‌ها",
        (Locale::Fa, Area::Matches) => "تطبیق‌ها",
        (Locale::Fa, Area::Inbox) => "صندوق پیام",
        (Locale::Fa, Area::Agent) => "عامل",
        (Locale::Fa, Area::Settings) => "تنظیمات",
        (Locale::Fa, Area::Ops) => "عملیات",
    }
    .to_string()
}

pub fn back_label(locale: Locale) -> String {
    locale.pick("Back", "بازگشت").to_string()
}

pub fn coming_soon(locale: Locale, area: Area) -> String {
    match locale {
        Locale::En => format!("{} is coming soon.", area_label(locale, area)),
        Locale::Fa => format!("{} به‌زودی. ", area_label(locale, area)),
    }
}

pub fn not_permitted(locale: Locale) -> String {
    pick(locale, "You do not have permission for that.", "شما به آن دسترسی ندارید.")
}

pub fn stale_button(locale: Locale) -> String {
    pick(locale, "That button is out of date.", "این دکمه قدیمی است.")
}

pub fn cancelled(locale: Locale) -> String {
    pick(locale, "Cleared.", "پاک شد.")
}

pub fn language_prompt(locale: Locale) -> String {
    match locale {
        Locale::En => "Choose a language.".to_string(),
        Locale::Fa => "یک زبان انتخاب کنید.".to_string(),
    }
}

pub fn language_changed(locale: Locale) -> String {
    pick(locale, "Language set to English.", "زبان روی فارسی تنظیم شد.")
}

/// The one fixed refusal an allowlisted-private-but-unknown chat gets, at most once an hour. Bilingual on purpose.
pub fn refusal() -> String {
    "This is the Matchwise staff bot and this chat is not on the staff list.\n\
     این ربات پرسنل مچ‌وایز است و این گفتگو در فهرست پرسنل نیست.".to_string()
}

pub fn welcome(locale: Locale) -> String {
    match locale {
        Locale::En => "<b>Matchwise staff bot</b>\n/start opens the menu. /ops (owners) shows the operation.".to_string(),
        Locale::Fa => "<b>ربات پرسنل مچ‌وایز</b>\n/start منو را باز می‌کند. /ops (ویژهٔ مالک) وضعیت عملیات را نشان می‌دهد.".to_string(),
    }
}

pub fn help(locale: Locale) -> String {
    match locale {
        Locale::En => "<b>Commands</b>\n\
     /start - the home menu\n\
     /menu - the home menu\n\
     /language - switch language\n\
     /cancel - clear what you were doing\n\
     /ops - the operation (owners only)"
            .to_string(),
        Locale::Fa => "<b>دستورها</b>\n\
     /start - منوی خانه\n\
     /menu - منوی خانه\n\
     /language - تغییر زبان\n\
     /cancel - پاک کردن کار در جریان\n\
     /ops - عملیات (ویژهٔ مالک)"
            .to_string(),
    }
}

pub fn ops_title(locale: Locale) -> String {
    match locale {
        Locale::En => "<b>Operation</b>".to_string(),
        Locale::Fa => "<b>عملیات</b>".to_string(),
    }
}

pub fn ops_button(locale: Locale, action: &str) -> String {
    let (en, fa) = match action {
        "status" => ("Status", "وضعیت"),
        "pause" => ("Pause", "توقف"),
        "resume" => ("Resume", "ادامه"),
        "spend" => ("Spend", "هزینه"),
        "digest" => ("Digest", "خلاصه"),
        "reload" => ("Reload", "بارگذاری مجدد"),
        "doctor" => ("Doctor", "سلامت"),
        _ => (action, action),
    };
    locale.pick(en, fa).to_string()
}

pub fn reload_done(locale: Locale, restart_required: &[&str]) -> String {
    let list = if restart_required.is_empty() {
        locale.pick("none", "هیچ").to_string()
    } else {
        restart_required.join(", ")
    };
    match locale {
        Locale::En => format!("Reloaded. Restart required for: {list}."),
        Locale::Fa => format!("بارگذاری مجدد انجام شد. نیاز به راه‌اندازی دوباره برای: {list}."),
    }
}

pub fn doctor_title(locale: Locale) -> String {
    match locale {
        Locale::En => "<b>Doctor</b>".to_string(),
        Locale::Fa => "<b>سلامت سیستم</b>".to_string(),
    }
}

pub fn veto_usage(locale: Locale) -> String {
    pick(locale, "usage: /ops veto <run_id>", "کاربرد: /ops veto <run_id>")
}

pub fn failed(locale: Locale, error: &str) -> String {
    match locale {
        Locale::En => format!("Failed: {}", esc(error)),
        Locale::Fa => format!("ناموفق: {}", esc(error)),
    }
}

/// The Cancel button every open flow prompt carries so a half-finished flow is never left behind.
pub fn cancel_button(locale: Locale) -> crate::telegram::types::InlineButton {
    button(locale.pick("✖ Cancel", "✖ لغو"), "flow:cancel")
}

/// The Cancel button on the field-edit prompt: it closes the edit without changing the stored value.
pub fn edit_cancel_button(locale: Locale) -> crate::telegram::types::InlineButton {
    button(locale.pick("✖ Cancel, keep current value", "✖ لغو، بدون تغییر"), "flow:cancel")
}

/// A typed-flow prompt: a message that asks for input, with one Cancel button.
pub fn flow_prompt(chat_id: i64, locale: Locale, text: impl Into<String>) -> Reply {
    Reply::Send { chat_id, text: text.into(), keyboard: Some(vec![vec![cancel_button(locale)]]) }
}

/// Append the Cancel button to a prompt that already carries an inline keyboard.
pub fn with_cancel(reply: Reply, locale: Locale) -> Reply {
    match reply {
        Reply::Send { chat_id, text, mut keyboard } => {
            keyboard.get_or_insert_with(Vec::new).push(vec![cancel_button(locale)]);
            Reply::Send { chat_id, text, keyboard }
        }
        other => other,
    }
}

/// Append the field-edit Cancel button (which says the value is kept) to a prompt.
pub fn with_edit_cancel(reply: Reply, locale: Locale) -> Reply {
    match reply {
        Reply::Send { chat_id, text, mut keyboard } => {
            keyboard.get_or_insert_with(Vec::new).push(vec![edit_cancel_button(locale)]);
            Reply::Send { chat_id, text, keyboard }
        }
        other => other,
    }
}

/// Confirmation after a field edit is cancelled: the stored value is untouched.
pub fn edit_cancelled(locale: Locale) -> String {
    pick(locale, "Cancelled; nothing changed.", "لغو شد؛ چیزی تغییر نکرد.")
}

/// A short, localized label for an open flow, used when an idle one is cancelled.
pub fn flow_label(locale: Locale, flow: &str) -> String {
    let (en, fa) = match flow {
        "inbox_reply" => ("replying to a candidate", "پاسخ به یک داوطلب"),
        "inbox_request_info" => ("asking a candidate for information", "درخواست اطلاعات از یک داوطلب"),
        "match_reject" => ("rejecting a match", "رد یک تطبیق"),
        "match_override" => ("overriding a match", "استثنا در یک تطبیق"),
        "match_hold" => ("putting a match on hold", "نگه‌داشتن یک تطبیق"),
        "match_note" => ("adding a match note", "افزودن یادداشت تطبیق"),
        "profile_edit" => ("editing a profile", "ویرایش یک پروفایل"),
        "profile_photo_add" => ("adding a photo", "افزودن یک عکس"),
        "leftover_edit" => ("editing a suggestion", "ویرایش یک پیشنهاد"),
        "batch_upload" => ("uploading a file", "بارگذاری یک فایل"),
        "adv_upload" => ("uploading a configuration file", "بارگذاری یک فایل تنظیمات"),
        "set_api_key" => ("setting the API key", "تنظیم کلید API"),
        "ai_base_url" => ("setting the base URL", "تنظیم نشانی پایه"),
        "ai_model" => ("setting the model", "تنظیم مدل"),
        "reg_cap" => ("setting the registration cap", "تنظیم سقف ثبت‌نام"),
        "block_add" => ("adding a blocked chat", "افزودن یک گفتگوی مسدود"),
        "intake_edit" => ("editing an intake setting", "ویرایش یک تنظیم ورودی"),
        "budget_edit" => ("editing a budget", "ویرایش یک بودجه"),
        "preset_name" => ("naming a preset", "نام‌گذاری یک پیش‌تنظیم"),
        _ => ("a previous action", "یک کار پیشین"),
    };
    locale.pick(en, fa).to_string()
}

/// The notice shown when a flow was idle long enough to be cleared.
pub fn flow_expired(locale: Locale, label: &str) -> String {
    match locale {
        Locale::En => format!("Your earlier “{label}” was cancelled."),
        Locale::Fa => format!("کار پیشین «{label}» لغو شد."),
    }
}
