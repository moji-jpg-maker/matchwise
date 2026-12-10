//! Staff bot texts, rendered in the operator's language. Everything user-supplied goes through [`esc`]; nothing
//! here carries profile text, names, scores or identifiers.

use matchmaking_core::Locale;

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
