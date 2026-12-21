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
        (Locale::Fa, Area::Agent) => "دستیار هوشمند",
        (Locale::Fa, Area::Settings) => "تنظیمات",
        (Locale::Fa, Area::Ops) => "عملیات",
    }
    .to_string()
}

pub fn back_label(locale: Locale) -> String {
    locale.pick("Back", "بازگشت").to_string()
}

pub fn not_permitted(locale: Locale) -> String {
    pick(locale, "This action requires the owner role.", "این کار به نقش مالک نیاز دارد.")
}

fn back_reply(chat_id: i64, locale: Locale, text: String) -> Reply {
    Reply::with_keyboard(chat_id, text, vec![vec![button(back_label(locale), "home:back")]])
}

pub(super) fn permission_reply(chat_id: i64, locale: Locale) -> Reply {
    back_reply(chat_id, locale, not_permitted(locale))
}

pub(super) fn stale_reply(chat_id: i64, locale: Locale) -> Reply {
    crate::runtime::metrics::inc_telegram_stale_callback("staff_button");
    back_reply(chat_id, locale, pick(locale, "This button is out of date. Go back to open the current menu.", "این دکمه قدیمی است. برای باز کردن منوی فعلی بازگردید."))
}

pub(crate) fn error_reply(chat_id: i64, locale: Locale, reference: &str) -> Reply {
    back_reply(chat_id, locale, with_reference(locale, failure(locale, Failure::Internal), reference))
}

pub(super) fn with_reference(locale: Locale, message: String, reference: &str) -> String {
    format!("{message}\n{} {reference}", locale.pick("Ref", "کد پیگیری"))
}

pub fn stale_button(locale: Locale) -> String {
    pick(locale, "This button is out of date.", "این دکمه قدیمی است.")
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
    if error == locale.pick("Held: an invite is needed before this introduction can be sent", "نگه داشته شد: پیش از ارسال این معرفی، دعوت‌نامه لازم است") {
        return pick(locale, "Held: invite the unconnected candidate before sending this introduction.", "ارسال معرفی متوقف شد. ابتدا برای متقاضی دعوت‌نامه بفرستید.");
    }
    if error == locale.pick("This person already has this questionnaire open", "این فرد هم‌اکنون این پرسشنامه را باز دارد") {
        return pick(locale, "This person already has this questionnaire open. Check their responses for progress.", "این فرد هم‌اکنون این پرسشنامه را باز دارد. برای دیدن پیشرفت، پاسخ‌های او را بررسی کنید.");
    }
    let reference = uuid::Uuid::new_v4().simple().to_string()[..6].to_uppercase();
    let category = Failure::classify(error);
    log::warn!("Staff action failed (ref {reference}, {})", category.as_str());
    with_reference(locale, failure(locale, category), &reference)
}

/// A plain-language reason for a failed action. Raw errors belong in the logs and the job row, never in a message a
/// person reads, so callers map their error to one of these before rendering it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// No model can be reached: turned off, no provider configured, or no key.
    AiUnavailable,
    /// A person paused the bot or closed the AI gate.
    AiPaused,
    /// The action ran out of time.
    TimedOut,
    /// A file could not be read or understood.
    FileUnreadable,
    /// Telegram or the network could not be reached.
    Telegram,
    /// Anything else; no internal detail is shown.
    Internal,
}

/// Map a raw error string to a category. Best-effort and intentionally conservative: an unrecognised error is
/// reported as an internal error rather than leaking its text.
impl Failure {
    /// A short stable code stored on a job row (never shown to a person).
    pub fn as_str(self) -> &'static str {
        match self {
            Failure::AiUnavailable => "ai_unavailable",
            Failure::AiPaused => "ai_paused",
            Failure::TimedOut => "timed_out",
            Failure::FileUnreadable => "file_unreadable",
            Failure::Telegram => "telegram",
            Failure::Internal => "internal",
        }
    }

    pub fn classify(error: &str) -> Failure {
        let e = error.to_ascii_lowercase();
        let paused = e.contains("paused")
            || (e.contains("gate") && e.contains("closed"))
            || e.contains("budget")
            || e.contains("model_call_limit");
        let timeout = e.contains("timed out") || e.contains("timeout") || e.contains("took too long");
        let unreadable = e.contains("utf-8") || e.contains("not utf") || e.contains("unreadable") || e.contains("could not read");
        let telegram = e.contains("network") || e.contains("connect") || e.contains("telegram") || e.contains("file is no longer");
        let unavailable = e.contains("turned off") || e.contains("no provider") || e.contains("api key") || e.contains("unavailable")
            || e.contains("no model") || e.contains("provider") || e.contains("cloud notice");
        if paused {
            Failure::AiPaused
        } else if timeout {
            Failure::TimedOut
        } else if unreadable {
            Failure::FileUnreadable
        } else if telegram {
            Failure::Telegram
        } else if unavailable {
            Failure::AiUnavailable
        } else {
            Failure::Internal
        }
    }
}

pub fn failure(locale: Locale, category: Failure) -> String {
    match (locale, category) {
        (Locale::En, Failure::AiUnavailable) => "The AI model is unavailable right now. Please try again later.".to_string(),
        (Locale::En, Failure::AiPaused) => "This is waiting — AI is paused by an owner.".to_string(),
        (Locale::En, Failure::TimedOut) => "This took too long and was stopped. Try again.".to_string(),
        (Locale::En, Failure::FileUnreadable) => "That file could not be read.".to_string(),
        (Locale::En, Failure::Telegram) => "Telegram had a problem. Please try again in a moment.".to_string(),
        (Locale::En, Failure::Internal) => "Couldn’t finish that. Check the current state before trying again.".to_string(),
        (Locale::Fa, Failure::AiUnavailable) => "هوش مصنوعی در دسترس نیست. لطفاً بعداً دوباره تلاش کنید.".to_string(),
        (Locale::Fa, Failure::AiPaused) => "در انتظار — هوش مصنوعی توسط مدیر متوقف شده است.".to_string(),
        (Locale::Fa, Failure::TimedOut) => "این کار بیش از حد طول کشید و متوقف شد. دوباره تلاش کنید.".to_string(),
        (Locale::Fa, Failure::FileUnreadable) => "خواندن آن فایل ممکن نشد.".to_string(),
        (Locale::Fa, Failure::Telegram) => "تلگرام مشکل داشت. لطفاً کمی بعد دوباره تلاش کنید.".to_string(),
        (Locale::Fa, Failure::Internal) => "این کار انجام نشد. پیش از تلاش دوباره، وضعیت فعلی را بررسی کنید.".to_string(),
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
        "match_reject" => ("rejecting a match", "رد یک فرد متناسب"),
        "match_override" => ("overriding a match", "استثنا در یک فرد متناسب"),
        "match_hold" => ("putting a match on hold", "نگه‌داشتن یک فرد متناسب"),
        "match_note" => ("adding a match note", "افزودن یادداشت فرد متناسب"),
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

/// The named stages a job reports. Percentages are never shown for model calls, scoring or exports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageName {
    GatheringFacts,
    Writing,
    RunningAgent,
    Scoring,
    Ranking,
    BuildingFile,
    RunningChecks,
    CheckingFile,
    ReadingEntries,
    BuildingProfiles,
}

impl StageName {
    fn label(self, locale: Locale) -> &'static str {
        match self {
            StageName::GatheringFacts => locale.pick("Gathering profile facts", "جمع‌آوری اطلاعات پروفایل"),
            StageName::Writing => locale.pick("Asking the AI model", "پرسش از مدل هوش مصنوعی"),
            StageName::RunningAgent => locale.pick("Running the agent", "اجرای دستیار هوشمند"),
            StageName::Scoring => locale.pick("Scoring candidates", "امتیازدهی به گزینه‌ها"),
            StageName::Ranking => locale.pick("Ranking", "رتبه‌بندی"),
            StageName::BuildingFile => locale.pick("Building the file", "ساخت فایل"),
            StageName::RunningChecks => locale.pick("Running checks", "اجرای بررسی‌ها"),
            StageName::CheckingFile => locale.pick("Checking the file", "بررسی فایل"),
            StageName::ReadingEntries => locale.pick("Reading entries", "خواندن ورودی‌ها"),
            StageName::BuildingProfiles => locale.pick("Building profiles", "ساخت پروفایل‌ها"),
        }
    }
}

/// "Step 2 of 3: Asking the AI model". `step`/`total` are shown as plain numbers.
pub fn job_stage(locale: Locale, step: i64, total: i64, name: StageName) -> String {
    match locale {
        Locale::En => format!("Step {step} of {total}: {}", name.label(locale)),
        Locale::Fa => format!("گام {step} از {total}: {}", name.label(locale)),
    }
}

pub fn job_done(locale: Locale) -> String {
    pick(locale, "✅ Done.", "✅ انجام شد.")
}

pub fn job_restarted(locale: Locale) -> String {
    pick(locale, "🔁 Restarted — resuming…", "🔁 از نو آغاز شد — ادامه…")
}

pub fn job_retrying(locale: Locale, attempt: i64, total: i64) -> String {
    match locale {
        Locale::En => format!("🔁 The AI model didn't respond — retrying ({attempt} of {total})…"),
        Locale::Fa => format!("🔁 مدل هوش مصنوعی پاسخ نداد — تلاش دوباره ({attempt} از {total})…"),
    }
}

/// The heartbeat shown while a job runs long. It never shows a percentage, only how long it has been. Past the
/// kind's soft threshold it adds that this is taking longer than usual and the bot stays usable.
pub fn job_still_working(locale: Locale, secs: u64, taking_long: bool) -> String {
    let elapsed = if secs < 90 {
        match locale {
            Locale::En => format!("{secs}s"),
            Locale::Fa => format!("{secs} ثانیه"),
        }
    } else {
        let minutes = secs / 60;
        match locale {
            Locale::En => format!("{minutes} min"),
            Locale::Fa => format!("{minutes} دقیقه"),
        }
    };
    match (locale, taking_long) {
        (Locale::En, false) => format!("… Still working — {elapsed}."),
        (Locale::En, true) => format!("… Still working — taking longer than usual ({elapsed}). You can keep using the bot."),
        (Locale::Fa, false) => format!("… هنوز در حال کار — {elapsed}."),
        (Locale::Fa, true) => format!("… هنوز در حال کار — بیشتر از معمول طول کشیده ({elapsed}). می‌توانید از ربات استفاده کنید."),
    }
}

pub fn job_cancelled(locale: Locale) -> String {
    pick(locale, "⏹ Stopped.", "⏹ متوقف شد.")
}

pub fn job_cancelled_agent(locale: Locale) -> String {
    pick(
        locale,
        "⏹ Stopped. Steps already applied stay; you can undo them from the profile.",
        "⏹ متوقف شد. گام‌هایی که اجرا شده‌اند می‌مانند؛ می‌توانید از پروفایل آن‌ها را برگردانید.",
    )
}

pub fn cancel_label(locale: Locale) -> String {
    pick(locale, "✖ Cancel", "✖ لغو")
}

pub fn retry_label(locale: Locale) -> String {
    pick(locale, "↻ Retry", "↻ تلاش دوباره")
}

pub fn agent_started(locale: Locale, runs: usize) -> String {
    match locale {
        Locale::En => format!("Started {runs} agent run(s)."),
        Locale::Fa => format!("{runs} اجرای دستیار هوشمند آغاز شد."),
    }
}

pub fn home_row(loc: Locale) -> Vec<crate::telegram::types::InlineButton> {
    vec![crate::telegram::types::button(loc.pick("🏠 Main menu", "🏠 منوی اصلی"), "home:back")]
}

pub fn unfinished_step_dropped(loc: Locale) -> &'static str {
    loc.pick("The unfinished step was dropped.", "مرحلهٔ ناتمام کنار گذاشته شد.")
}
