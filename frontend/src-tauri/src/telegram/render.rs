//! Message texts (Telegram HTML), rendered in the recipient's language. Everything user-supplied goes through [`esc`].

use matchmaking_core::{display_entry_in, display_value_in, localize_digits, FieldRegistry, IntroCard, Locale, MatchStatus, Profile, Provenance};

pub(super) fn template_progress(locale: Locale, percent: u8, count: usize, outcome: Option<&str>) -> String {
    let digits = |number: usize| localize_digits(locale, &number.to_string());
    let cells = usize::from(percent.min(100)).div_ceil(10);
    let bar = format!("{}{} {}%", "▓".repeat(cells), "░".repeat(10 - cells), digits(percent.into()));
    if let Some(outcome) = outcome {
        let result = if outcome == "ok" {
            format!("{} {} {}", locale.pick("✅ Profile read:", "✅ خواندن پروفایل تمام شد:"), digits(count), locale.pick("fields filled.", "مورد پر شد."))
        } else {
            locale.pick("⚠️ Some of your profile could not be read automatically. I'll ask for the remaining details.", "⚠️ بخشی از پروفایل خودکار خوانده نشد. موارد باقی‌مانده را می‌پرسم.").into()
        };
        return format!("{result}\n{bar}\n{}", locale.pick("If no question arrives, send /start.", "اگر پرسشی نیامد، این دستور را بفرستید:\n/start"));
    }
    let mark = |ready| if ready { "✅" } else { "⏳" };
    format!("✅ {}\n✅ {} ({})\n{} {}\n{} {}\n{bar}\n{}",
        locale.pick("Profile received", "پروفایل دریافت شد"),
        locale.pick("Read template", "خواندن قالب"),
        locale.pick(&format!("{} fields", digits(count)), &format!("{} مورد", digits(count))),
        mark(percent >= 90), locale.pick("Fill remaining details", "تکمیل موارد باقی‌مانده"),
        mark(percent >= 95), locale.pick("Check what's missing", "بررسی موارد ناقص"),
        locale.pick("Please wait. I'll only ask what's missing. You can send photos while you wait.", "لطفاً تا پایان صبر کنید؛ بعد فقط موارد ناقص را می‌پرسم. در این مدت می‌توانید عکس بفرستید."))
}

pub(super) fn template_busy(locale: Locale) -> &'static str {
    locale.pick("I’m still reading your profile. You can send photos while you wait.", "هنوز در حال خواندن پروفایل شما هستم. در این مدت می‌توانید عکس بفرستید.")
}

pub(super) fn template_review_notice(locale: Locale) -> &'static str {
    locale.pick("\nSome answers were read automatically. You can edit them.\n",
        "\nبعضی پاسخ‌ها به‌طور خودکار خوانده شده‌اند. می‌توانید آن‌ها را ویرایش کنید.\n")
}

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The one text shown when an update fails for a reason we cannot explain to the person. Persian-first, since both
/// bots serve Persian speakers by default.
pub fn photo_save_error(locale: Locale) -> &'static str {
    locale.pick("Your photo wasn’t saved. Please send it again.", "این عکس ذخیره نشد؛ لطفاً دوباره بفرستید.")
}

pub fn generic_error(locale: Locale) -> String {
    locale
        .pick(
            "Sorry, something went wrong on my side. Please try again in a moment.",
            "درخواست انجام نشد. کمی بعد دوباره تلاش کنید.",
        )
        .to_string()
}

/// The toast shown on a button press that has not been answered yet. It tells the person the bot heard them and is
/// working, so the spinner is never their only feedback.
pub fn working_text(locale: Locale) -> String {
    locale.pick("Working…", "در حال انجام…").to_string()
}

/// Telegram's hard limit is 4096 characters. Cut a little below it, then mark what was dropped.
pub const MAX_MESSAGE_CHARS: usize = 4000;

/// Keep a message under Telegram's length limit. The body is cut at the last newline before `max` (so a `<b>` tag
/// that opens and closes on one line is never split) and a marker with the number of dropped lines is appended.
pub fn fit_html(text: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        return text.to_string();
    }
    let total_lines = text.matches('\n').count() + 1;
    let window = max.min(chars.len());
    let head: String = match chars[..window].iter().rposition(|c| *c == '\n') {
        Some(pos) => chars[..pos].iter().collect(),
        None => chars[..window].iter().collect(),
    };
    let head_lines = head.matches('\n').count() + 1;
    let dropped = total_lines.saturating_sub(head_lines);
    format!("{head}\n… (+{dropped} lines)")
}

pub fn agent_message_text(locale: Locale, text: &str) -> String {
    user_text(locale, text)
}

/// Escapes user text and, in right-to-left languages, isolates it so Latin names and numbers keep their place in the sentence.
pub fn user_text(locale: Locale, s: &str) -> String {
    let escaped = esc(s);
    match locale {
        Locale::En => escaped,
        Locale::Fa => format!("\u{2068}{escaped}\u{2069}"),
    }
}

fn number(locale: Locale, n: impl std::fmt::Display) -> String {
    localize_digits(locale, &n.to_string())
}

pub fn language_prompt_text() -> String {
    "<b>Language / زبان</b>\nChoose a language. / یک زبان انتخاب کنید.".to_string()
}

pub fn language_changed_text(locale: Locale) -> String {
    locale.pick("Language set to English.", "زبان روی فارسی تنظیم شد.").to_string()
}

// ------------------------------------------------------------------ self-registration

pub fn registration_language_text(locale: Locale) -> String {
    locale
        .pick(
            "<b>Welcome</b>\nLet's set up your profile. First, choose a language. You can stop at any time with /stop.",
            "<b>خوش آمدید</b>\nبیایید پروفایل شما را بسازیم. ابتدا یک زبان انتخاب کنید. برای توقف در هر زمان: /stop",
        )
        .to_string()
}

pub fn registration_challenge_text(locale: Locale) -> String {
    locale
        .pick(
            "To make sure you are a human and not a bot, tap the button below.",
            "برای اینکه مطمئن شویم شما آدمیزاد هستید و ربات نیستید، دکمه زیر را بزنید.",
        )
        .to_string()
}

pub fn registration_challenge_button(locale: Locale) -> &'static str {
    locale.pick("I am a person", "من یک انسان هستم")
}

pub fn registration_welcome_text(locale: Locale) -> String {
    locale
        .pick(
            "<b>Let's build your profile.</b>\nYou have two options:\n1. <b>Send your full profile:</b> Copy the template in the next message, fill it in, and send it as one message. Keep the labels and write your answers after each colon. Send photos in any order, before or after your profile, one at a time or together.\n2. <b>Answer questions:</b> Answer the questions one at a time and send photos whenever you like.\nIf you send a full profile, I'll only ask for missing details.\nIf your profile is incomplete, we won't introduce anyone to you.",
            "<b>بیایید پروفایل شما را بسازیم.</b>\nدو راه دارید:\n۱. <b>ارسال پروفایل کامل:</b> قالب پیام بعدی را کپی کنید، پر کنید و در یک پیام بفرستید. عکس‌هایتان را هم به هر ترتیبی بفرستید؛ قبل یا بعد از پروفایل، تکی یا چندتایی.\n۲. <b>پاسخ به پرسش‌ها:</b> به پرسش‌هایی که در ادامه می‌آید یکی‌یکی پاسخ دهید و هر وقت خواستید عکس بفرستید.\nاگر پروفایل کامل بفرستید، فقط مواردی را می‌پرسم که در آن نیامده است.\nاگر پروفایلتان کامل نباشد کسی را به شما معرفی نمی‌کنیم.",
        )
        .to_string()
}

pub fn profile_template_text(locale: Locale) -> String {
    let labels = match locale {
        Locale::En => matchmaking_core::CANDIDATE_TEMPLATE_EN.as_slice(),
        Locale::Fa => matchmaking_core::CANDIDATE_TEMPLATE,
    };
    let mut lines: Vec<_> = matchmaking_core::CANDIDATE_TEMPLATE.iter().enumerate().map(|(index, label)| {
        match index {
            0 => format!("🌷{label} :"),
            20 => format!("🌸{label}:"),
            _ => format!("🌷{label}:"),
        }
    }).collect();
    lines.push(locale.pick("🌷Photo of me 👇", "🌷عکس من 👇").into());
    lines.join("\n")
}

pub fn registration_complete_text(locale: Locale) -> String {
    locale
        .pick(
            "Your profile was saved. Your matchmaker can now see it.",
            "پروفایل شما ذخیره شد و مشاورتان اکنون آن را می‌بیند.",
        )
        .to_string()
}

/// The candidate can leave the questionnaire without losing the draft.
pub fn exit_wizard_button(locale: Locale) -> &'static str {
    locale.pick("Pause", "توقف موقت")
}

pub fn wizard_paused_text(locale: Locale) -> String {
    locale
        .pick(
            "Your draft is saved. Send /start to continue.",
            "پیش‌نویس شما ذخیره شد. برای ادامه: /start",
        )
        .to_string()
}

pub fn registration_photo_prompt(locale: Locale, has_photo: bool) -> String {
    let base = locale.pick(
        "Please send at least one photo of yourself. You can send several photos together.",
        "حداقل یک عکس از خودتان بفرستید. می‌توانید چند عکس را با هم بفرستید.",
    );
    if has_photo {
        format!("{base}\n{}", locale.pick("Tap Continue when you are done.", "وقتی تمام شد «ادامه» را بزنید."))
    } else {
        base.to_string()
    }
}

pub fn registration_photo_continue_button(locale: Locale) -> &'static str {
    locale.pick("Continue", "ادامه")
}

pub fn registration_photo_needed_text(locale: Locale) -> String {
    locale
        .pick("Send at least 1 profile photo to finish.", "برای پایان، دست‌کم ۱ عکس پروفایل بفرستید.")
        .to_string()
}

/// The six guided sections, in order.
pub fn section_title(locale: Locale, index: usize) -> &'static str {
    const FA: [&str; 6] = ["هویت", "ظاهر", "خانواده", "تحصیلات و شغل", "دین و سبک زندگی", "ترجیحات همسر"];
    const EN: [&str; 6] = ["Identity", "Appearance", "Family", "Education and work", "Religion and lifestyle", "Partner preferences"];
    let list = match locale {
        Locale::En => EN,
        Locale::Fa => FA,
    };
    list.get(index).copied().unwrap_or(list[5])
}

pub fn contact_request_text(locale: Locale) -> String {
    locale
        .pick(
            "Type your main phone number",
            "شماره خط اصلی خود را تایپ کنید",
        )
        .to_string()
}

/// Acknowledges a pasted profile template. It states only how many fields were read; no value is ever repeated.
pub fn template_received_text(locale: Locale, read: usize) -> String {
    match locale {
        Locale::En => format!(
            "<b>Profile received</b>\n{} fields were read from your template. I will ask the remaining questions next.",
            number(locale, read)
        ),
        Locale::Fa => format!(
            "<b>پروفایل دریافت شد</b>\n{} مورد از قالب شما خوانده شد. پرسش‌های باقی‌مانده را ادامه می‌دهم.",
            number(locale, read)
        ),
    }
}

pub fn phone_invalid_text(locale: Locale) -> String {
    locale
        .pick(
            "That phone number does not look right. Please send it again, for example +989121234567.",
            "این شماره تلفن درست به نظر نمی‌رسد. لطفاً دوباره بفرستید، مثلاً +989121234567.",
        )
        .to_string()
}

pub fn date_invalid_text(locale: Locale) -> String {
    locale
        .pick(
            "That date does not look right. Please send it as 1370/10/12 or 1991-12-31.",
            "این تاریخ درست به نظر نمی‌رسد. لطفاً آن را به شکل ۱۳۷۰/۱۰/۱۲ یا ۱۹۹۱-۱۲-۳۱ بفرستید.",
        )
        .to_string()
}

pub fn review_text(locale: Locale) -> String {
    locale
        .pick(
            "<b>Review your profile</b>\nCheck the details below, then save your profile.",
            "<b>مرور پروفایل</b>\nاطلاعات زیر را بررسی و سپس پروفایل را ذخیره کنید.",
        )
        .to_string()
}

pub fn review_confirm_button(locale: Locale) -> &'static str {
    locale.pick("Save profile", "ذخیره پروفایل")
}

pub fn review_edit_button(locale: Locale) -> &'static str {
    locale.pick("Edit a section", "ویرایش یک بخش")
}

pub fn back_button(locale: Locale) -> &'static str {
    locale.pick("Back", "قبلی")
}

pub fn next_button(locale: Locale) -> &'static str {
    locale.pick("Next", "بعدی")
}

pub fn not_important_button(locale: Locale) -> &'static str {
    locale.pick("Not important", "مهم نیست")
}

pub fn registration_completed_notice_text(locale: Locale) -> String {
    locale
        .pick(
            "Your profile is complete and your matchmaker can now see it.",
            "پروفایل شما کامل شد و مشاورتان اکنون آن را می‌بیند.",
        )
        .to_string()
}

pub fn registration_reminder_text(locale: Locale, second: bool) -> String {
    match (locale, second) {
        (Locale::En, false) => "You started setting up your profile but it is not finished yet. Reply /start to carry on where you left off.".to_string(),
        (Locale::En, true) => "Your profile is still unfinished and will be removed in a few days. Reply /start to finish it.".to_string(),
        (Locale::Fa, false) => "شروع به ساختن پروفایل خود کردید اما هنوز کامل نشده است. برای ادامه از همان مرحله: /start".to_string(),
        (Locale::Fa, true) => "پروفایل شما هنوز ناتمام است و تا چند روز دیگر حذف می‌شود. برای تکمیل پروفایل: /start".to_string(),
    }
}

pub fn registration_closed_text(locale: Locale) -> String {
    locale
        .pick(
            "Registration is not open right now. Please ask your matchmaker for an invitation.",
            "ثبت‌نام اکنون باز نیست. لطفاً از مشاور خود دعوت‌نامه بخواهید.",
        )
        .to_string()
}

pub fn registration_paused_text(locale: Locale) -> String {
    locale
        .pick(
            "You have reached the daily limit for new registrations. Please try again tomorrow.",
            "به سقف روزانه ثبت‌نام‌های جدید رسیده‌اید. لطفاً فردا دوباره تلاش کنید.",
        )
        .to_string()
}

/// The hourly new-chat cap: a temporary rush, not the daily quota.
pub fn registration_busy_text(locale: Locale) -> String {
    locale
        .pick(
            "Many people are registering right now, please try again in an hour.",
            "همین حالا افراد زیادی در حال ثبت‌نام هستند، لطفاً یک ساعت دیگر دوباره تلاش کنید.",
        )
        .to_string()
}

pub fn too_many_messages_text(locale: Locale) -> String {
    locale
        .pick(
            "You are sending messages too quickly. Please wait a moment and try again.",
            "پیام‌ها را خیلی سریع می‌فرستید. لطفاً کمی صبر کنید و دوباره تلاش کنید.",
        )
        .to_string()
}

pub fn registration_stopped_text(locale: Locale) -> String {
    locale
        .pick(
            "Okay. I have stopped your registration and removed the draft. Send /start any time to begin again.",
            "باشه. ثبت‌نام شما را متوقف کردم و پیش‌نویس را حذف کردم. برای شروع دوباره: /start",
        )
        .to_string()
}

pub fn registration_button_stale_text(locale: Locale) -> String {
    locale
        .pick("This button is out of date. Send /start to begin again.", "این دکمه قدیمی است. برای شروع دوباره: /start")
        .to_string()
}

/// A tap on a registration button after the registration is already complete.
pub fn registration_already_complete_text(locale: Locale) -> String {
    locale.pick("Your registration is already complete.", "ثبت‌نام شما از قبل کامل شده است.").to_string()
}

// ------------------------------------------------------------------ claiming an imported profile

pub fn claim_review_button(locale: Locale) -> &'static str {
    locale.pick("All correct", "همه درست است")
}

pub fn claim_edit_button(locale: Locale) -> &'static str {
    locale.pick("Edit", "ویرایش")
}

pub fn claim_confirmed_text(locale: Locale) -> String {
    locale
        .pick(
            "Thank you. Your matchmaker can now see your profile.",
            "ممنون. مشاور شما اکنون پروفایل شما را می‌بیند.",
        )
        .to_string()
}

/// The review shown after a person consents to a profile their matchmaker filled in from an intake. It lists only
/// fields the AI or the local rules supplied; a field the person or matchmaker typed is not shown here. `None`
/// means there is nothing an AI or rule filled in, so the plain welcome is used instead.
pub fn claim_review_text(locale: Locale, profile: &Profile, registry: &FieldRegistry, report: &matchmaking_core::CompletionReport) -> Option<String> {
    let mut lines = vec![];
    for def in registry.defs() {
        let Some(entry) = profile.fields.get(&def.key) else { continue };
        if !matches!(entry.source, Provenance::AiInferred | Provenance::RuleExtracted) {
            continue;
        }
        if matchmaking_core::NEVER_SHARED.contains(&def.key.as_str())
            || def.key.starts_with("big5_")
            || (def.sensitive && matches!(def.kind, matchmaking_core::FieldKind::Number))
        {
            continue;
        }
        let label = esc(def.label_for(locale));
        if matches!(def.kind, matchmaking_core::FieldKind::Records(_)) {
            lines.push(format!("{label}: {}", locale.pick("saved", "ذخیره شد")));
            continue;
        }
        if let Some(t) = display_entry_in(registry, &def.key, entry, locale) {
            lines.push(format!("{label}: {}", user_text(locale, &t)));
        }
    }
    if lines.is_empty() {
        return None;
    }
    let mut out = format!(
        "<b>{}</b>\n{}\n\n",
        locale.pick("Please check your details", "لطفاً اطلاعات خود را بررسی کنید"),
        locale.pick(
            "Your matchmaker filled these in from what you sent. Check them and correct anything that is wrong.",
            "مشاور شما این موارد را از آنچه فرستادید پر کرده است. آن‌ها را بررسی کنید و هر چیزی را که نادرست است اصلاح کنید.",
        ),
    );
    for line in lines {
        out.push_str(&format!("• {line}\n"));
    }
    if !report.is_complete() {
        out.push('\n');
        out.push_str(&completion_issue_list(report, registry, locale));
    }
    Some(out)
}

// ------------------------------------------------------------------ candidate home menu

pub fn home_menu_text(locale: Locale, name: &str) -> String {
    match locale {
        Locale::En => format!("<b>Menu</b>\nHello, {}. What would you like to do?", esc(name)),
        Locale::Fa => format!("<b>منو</b>\nسلام {}. چه کاری می‌خواهید انجام دهید؟", user_text(locale, name)),
    }
}

pub fn home_profile_text(locale: Locale) -> String {
    locale
        .pick(
            "<b>My profile</b>\nSee what is saved, edit it, or manage your photos.",
            "<b>پروفایل من</b>\nآنچه ذخیره شده را ببینید، ویرایش کنید یا عکس‌هایتان را مدیریت کنید.",
        )
        .to_string()
}

pub fn home_photos_text(locale: Locale, count: usize) -> String {
    match locale {
        Locale::En => format!(
            "<b>Your photos</b> ({count})\nSend a photo here to add one. Tap Remove under a photo to delete it.",
        ),
        Locale::Fa => format!(
            "<b>عکس‌های شما</b> ({})\nبرای افزودن، یک عکس همین‌جا بفرستید. برای حذف، زیر هر عکس «حذف» را بزنید.",
            localize_digits(locale, &count.to_string())
        ),
    }
}

pub fn home_message_prompt_text(locale: Locale) -> String {
    locale
        .pick(
            "Write your message and I will pass it to your matchmaker. Send /cancel to stop.",
            "پیام خود را بنویسید تا برای مشاورتان بفرستم. برای توقف: /cancel",
        )
        .to_string()
}

pub fn home_delete_confirm_text(locale: Locale) -> String {
    locale
        .pick(
            "Ask your matchmaker to delete all your data? They will confirm once it is done.",
            "از مشاورتان بخواهید همه داده‌های شما را حذف کند؟ پس از انجام، تأیید خواهد کرد.",
        )
        .to_string()
}

/// The one message sent after a person's data has been erased. It holds no profile data.
pub fn farewell_text(locale: Locale) -> String {
    locale
        .pick(
            "Your data has been deleted. Thank you for using Matchwise.",
            "داده‌های شما حذف شد. از اینکه از Matchwise استفاده کردید سپاسگزاریم.",
        )
        .to_string()
}

pub fn help_text(locale: Locale) -> String {
    match locale {
        Locale::En => "<b>How this works</b>\n\
     Your matchmaker uses this chat to keep your profile complete and to introduce you to people who may suit you.\n\n\
     /menu or /start - open the menu\n\
     /chats - choose a conversation\n\
     /inbox - see your activity\n\
     /template - copy the profile template\n\
     /profile - see what is saved about you\n\
     /edit - complete or change your profile\n\
     /preferences - what you are looking for\n\
     /introductions - your introductions (/matches also works)\n\
     /questionnaires - questions your matchmaker would like you to answer\n\
     /status - where things stand\n\
     /settings - notifications and privacy\n\
     /language - change the language\n\n\
     Send a photo here and your matchmaker can add it to your profile.\n\
     Before sending a message, check which chat is open. To write to your matchmaker, choose “Message my matchmaker” from the menu.\n\
     /match followed by a number opens an introduction. /cancel pauses the current action.\n\
     /stop and /resume control notifications. /unlink disconnects this chat. /forget requests data deletion."
            .to_string(),
        Locale::Fa => "<b>این ربات چطور کار می‌کند</b>\n\
     مشاور شما از این گفتگو برای کامل نگه داشتن پروفایل شما و معرفی افرادی که ممکن است با شما سازگار باشند استفاده می‌کند.\n\n\
     باز کردن منو: /menu یا /start\n\
     انتخاب گفتگو: /chats\n\
     دیدن فعالیت‌ها: /inbox\n\
     دریافت قالب پروفایل: /template\n\
     دیدن اطلاعات ذخیره‌شده درباره شما: /profile\n\
     تکمیل یا ویرایش پروفایل: /edit\n\
     دیدن ترجیح‌ها: /preferences\n\
     معرفی‌های شما: /introductions یا /matches\n\
     پاسخ به پرسشنامه‌ها: /questionnaires\n\
     دیدن وضعیت: /status\n\
     تنظیم اعلان‌ها و حریم خصوصی: /settings\n\
     تغییر زبان: /language\n\n\
     عکس خود را همین‌جا بفرستید تا مشاورتان آن را به پروفایل شما اضافه کند.\n\
     پیش از فرستادن پیام، ببینید کدام گفتگو باز است. برای پیام دادن به مشاور، از منو «پیام به مشاور» را انتخاب کنید.\n\
     برای باز کردن معرفی، دستور و شماره را بفرستید؛ مثلاً:\n     /match ۱\n     برای توقف کار فعلی: /cancel\n\
     خاموش کردن اعلان‌ها: /stop\n     روشن کردن اعلان‌ها: /resume\n     قطع اتصال این گفتگو: /unlink\n     درخواست حذف داده‌ها: /forget"
            .to_string(),
    }
}

pub fn unlinked_text(locale: Locale) -> String {
    locale
        .pick(
            "This bot works with an invitation from your matchmaker. Please open the link they sent you, or ask them for a new one.",
            "این ربات با دعوت‌نامه مشاور شما کار می‌کند. لطفاً پیوندی را که برایتان فرستاده باز کنید یا از او پیوند تازه‌ای بخواهید.",
        )
        .to_string()
}

pub fn invalid_code_text(locale: Locale) -> String {
    locale
        .pick(
            "That invitation is not valid or has expired. Please ask your matchmaker for a new link.",
            "این دعوت‌نامه معتبر نیست یا منقضی شده است. لطفاً از مشاور خود پیوند تازه‌ای بخواهید.",
        )
        .to_string()
}

pub fn too_many_attempts_text(locale: Locale) -> String {
    locale
        .pick(
            "Too many attempts. Please wait an hour and try again, or ask your matchmaker for help.",
            "تلاش‌های بیش از حد. لطفاً یک ساعت صبر کنید و دوباره امتحان کنید یا از مشاور خود کمک بخواهید.",
        )
        .to_string()
}

/// The notice people agree to before anything else happens. Its wording is versioned (`CONSENT_VERSION`).
/// The Persian wording is a draft that needs legal review before release.
pub fn consent_text(locale: Locale) -> String {
    match locale {
        Locale::En => "<b>Please note:</b>\n\
     • The information you send here is passed to your matchmaker and kept in the singles database.\n\
     • When you are introduced to someone, we do not show them your name, phone number or Telegram username. But we do show them your photos.\n\
     • At any time you can stop by typing the command below\n\
     (/stop)\n\
     , unlink this chat\n\
     (/unlink)\n\
     or ask for your data to be deleted\n\
     (/forget)\n\
     .\n\n\
     Do you agree?"
            .to_string(),
        Locale::Fa => "<b>بدانید که:</b>\n\
     • اطلاعاتی که اینجا می‌فرستید برای مشاورتان فرستاده می‌شوند و در بانک اطلاعات مجردین نگهداری می‌شود.\n\
     • هنگامی که به کسی معرفی می‌شوید نام، شماره تلفن همراه و آیدی تلگرام شما را به او نشان نمی‌دهیم. اما عکس‌های شما را به او نشان می‌دهیم.\n\
     • هر زمان بخواهید می‌توانید با نوشتن دستور زیر متوقف شوید\n\
     (/stop)\n\
     ، اتصال این گفتگو را قطع کنید\n\
     (/unlink)\n\
     یا درخواست حذف اطلاعاتتان را بدهید\n\
     (/forget)\n\
     .\n\n\
     موافقید؟"
            .to_string(),
    }
}

pub fn consent_declined_text(locale: Locale) -> String {
    locale
        .pick(
            "No problem. I have unlinked this chat and will not send you anything. Your matchmaker can send you a new invitation if you change your mind.",
            "مشکلی نیست. اتصال این گفتگو را قطع کردم و چیزی برایتان نمی‌فرستم. اگر نظرتان عوض شد، مشاورتان می‌تواند دعوت‌نامه تازه‌ای بفرستد.",
        )
        .to_string()
}

pub fn photo_received_text(locale: Locale) -> String {
    locale
        .pick("Photo received — saving it now.", "عکس دریافت شد — در حال ذخیره‌سازی.")
        .to_string()
}

/// The acknowledgment edited once the bytes are in (or after the last attempt failed). Counts only, never a file
/// name or any other detail.
pub fn photo_ack_outcome(locale: Locale, saved: usize, failed: usize) -> String {
    match (locale, saved, failed) {
        (Locale::En, 0, 1) => "⚠️ 1 photo wasn’t saved. Send it again.".to_string(),
        (Locale::En, 0, n) => format!("⚠️ {n} photos couldn't be saved. Please send them again."),
        (Locale::En, n, 0) if n == 1 => "✅ 1 photo saved. Your matchmaker can see it.".to_string(),
        (Locale::En, n, 0) => format!("✅ {n} photos saved. Your matchmaker can see them."),
        (Locale::En, n, f) => format!("⚠️ {n} saved, {f} couldn't be saved. Please send the failed ones again."),
        (Locale::Fa, 0, 1) => "⚠️ ۱ عکس ذخیره نشد. دوباره بفرستید.".to_string(),
        (Locale::Fa, 0, n) => format!("⚠️ {} عکس ذخیره نشد. لطفاً دوباره بفرستید.", number(locale, n)),
        (Locale::Fa, n, 0) if n == 1 => "✅ ۱ عکس ذخیره شد. مشاورتان آن را می‌بیند.".to_string(),
        (Locale::Fa, n, 0) => format!("✅ {} عکس ذخیره شد. مشاورتان آن‌ها را می‌بیند.", number(locale, n)),
        (Locale::Fa, n, f) => format!(
            "⚠️ {} ذخیره شد، {} ذخیره نشد. لطفاً عکس‌های ناموفق را دوباره بفرستید.",
            number(locale, n),
            number(locale, f)
        ),
    }
}

pub fn only_photos_text(locale: Locale) -> String {
    locale
        .pick(
            "I can only take photos (JPEG, PNG or WebP). Please send the file as a photo.",
            "این فایل به‌عنوان عکس پذیرفته نشد. آن را به‌صورت عکس بفرستید.",
        )
        .to_string()
}

pub fn photo_too_large_text(locale: Locale) -> String {
    locale
        .pick("That photo is too large. Send a photo under 10 MB.", "این عکس خیلی بزرگ است. لطفاً عکسی زیر ۱۰ مگابایت بفرستید.")
        .to_string()
}

pub fn photo_limit_text(locale: Locale, limit: u32) -> String {
    match locale {
        Locale::En => format!("Your profile already has {limit} photos, which is the limit. Ask your matchmaker to remove one before sending more."),
        Locale::Fa => format!(
            "پروفایل شما از قبل {} عکس دارد و این سقف است. برای فرستادن عکس بیشتر از مشاورتان بخواهید یکی را حذف کند.",
            number(locale, limit)
        ),
    }
}

/// The inbox line for an incoming photo. One per album, not one per photo.
pub fn photo_inbox_marker() -> &'static str {
    "📷"
}

pub fn welcome_text(locale: Locale, name: &str) -> String {
    match locale {
        Locale::En => format!("Welcome, {}! You are linked. Send /edit to complete your profile, or /help to see what I can do.", esc(name)),
        Locale::Fa => format!("خوش آمدید، {}. پروفایل شما به این گفتگو متصل شد.\nبرای تکمیل پروفایل: /edit\nبرای دیدن دستورها: /help", user_text(locale, name)),
    }
}

/// A person's own profile. The four identity fields and psychological scores stay out; every other stored
/// field (health, finances, religion, children, ...) is shown, because sensitivity no longer gates visibility.
pub fn profile_summary(locale: Locale, profile: &Profile, registry: &FieldRegistry, context: &matchmaking_core::CompletionContext) -> String {
    let mut lines = vec![];
    for def in registry.defs() {
        let Some(v) = profile.get(&def.key) else { continue };
        if matchmaking_core::NEVER_SHARED.contains(&def.key.as_str())
            || def.key.starts_with("big5_")
            || (def.sensitive && matches!(def.kind, matchmaking_core::FieldKind::Number))
        {
            continue;
        }
        let label = esc(def.label_for(locale));
        if matches!(def.kind, matchmaking_core::FieldKind::Records(_)) {
            lines.push(format!("{label}: {}", locale.pick("saved", "ذخیره شد")));
            continue;
        }
        if let Some(t) = display_value_in(registry, &def.key, v, locale) {
            lines.push(format!("{label}: {}", user_text(locale, &t)));
        }
    }
    let mut out = format!("<b>{}</b>\n", locale.pick("Your profile", "پروفایل شما"));
    if lines.is_empty() {
        out.push_str(locale.pick("Nothing saved yet.\n", "هنوز چیزی ذخیره نشده است.\n"));
    }
    for l in lines {
        out.push_str(&format!("• {l}\n"));
    }
    let report = profile.completion_report(registry, context);
    if !report.issues.is_empty() {
        out.push_str(locale.pick("\nStill needed:\n", "\nهنوز لازم است:\n"));
        out.push_str(&completion_issue_list(&report, registry, locale));
        out.push_str(locale.pick("\nSend /edit to make changes.", "\nبرای ویرایش: /edit"));
    } else if let Some(c) = report.completeness {
        let percent = (c * 100.0).round();
        out.push_str(&match locale {
            Locale::En => format!("\n\nYour profile is {percent}% complete."),
            Locale::Fa => format!("\n\nپروفایل شما {} درصد کامل است.", number(locale, percent)),
        });
    }
    out
}

pub(crate) fn completion_issue_list(report: &matchmaking_core::CompletionReport, registry: &FieldRegistry, locale: Locale) -> String {
    report.issues.iter().map(|issue| completion_issue_text(issue, registry, locale)).collect::<Vec<_>>().join("\n")
}

pub(super) fn completion_issue_text(issue: &matchmaking_core::CompletionIssue, registry: &FieldRegistry, locale: Locale) -> String {
    let (label, reason, hint, _) = completion_guidance(issue, registry, locale);
    format!("⚠️ {}: {reason} — {hint}", esc(label))
}

pub(super) fn completion_guidance<'a>(issue: &'a matchmaking_core::CompletionIssue, registry: &'a FieldRegistry, locale: Locale) -> (&'a str, &'static str, &'static str, &'a str) {
    use matchmaking_core::CompletionIssueKind::*;
    let label = if issue.field == "photos" {
        locale.pick("Photos", "عکس‌ها")
    } else {
        registry.get(&issue.field).map_or(issue.field.as_str(), |def| def.label_for(locale))
    };
    let reason = match issue.kind {
        Missing => locale.pick("missing", "ثبت نشده"),
        Blank => locale.pick("blank", "خالی"),
        Invalid => locale.pick("invalid", "نامعتبر"),
        IncompleteRecord => locale.pick("entry incomplete", "جزئیات ناقص"),
        CountMismatch => locale.pick("count does not match", "تعداد مطابقت ندارد"),
        Contradiction => locale.pick("conflicts with another answer", "با پاسخ دیگری تناقض دارد"),
    };
    let (question, hint) = match issue.field.as_str() {
        "photos" => ("photos", locale.pick("Upload a clear profile photo.", "یک عکس واضح برای پروفایل بفرستید.")),
        "phone" => ("phone", locale.pick("Type your mobile number, for example 09121234567.", "شماره موبایل را تایپ کنید، مثلاً ۰۹۱۲۱۲۳۴۵۶۷.")),
        "age" | "date_of_birth" => ("date_of_birth", locale.pick("Enter a valid date of birth.", "تاریخ تولد معتبر وارد کنید.")),
        "children_count" | "children" => ("children", locale.pick("Update the number and details of your children.", "تعداد و اطلاعات فرزندان را اصلاح کنید.")),
        "partner_age_max" | "partner_age_min" => ("partner_age_min", locale.pick("Enter the desired age range.", "بازه سنی موردنظر را وارد کنید.")),
        "partner_height_max" | "partner_height_min" => ("partner_height_min", locale.pick("Enter the desired height range.", "بازه قد موردنظر را وارد کنید.")),
        key => (key, locale.pick("Provide a valid answer for this field.", "برای همین مورد پاسخ معتبر وارد کنید.")),
    };
    (label, reason, hint, question)
}

pub fn introduction_text(locale: Locale, card: &IntroCard, awaiting_answer: bool) -> String {
    let mut out = match locale {
        Locale::En => format!("<b>Introduction</b>\nYour matchmaker would like to introduce you to <b>{}</b>.\n", esc(&card.title)),
        Locale::Fa => format!("<b>معرفی</b>\nمشاور شما می‌خواهد شما را به <b>{}</b> معرفی کند.\n", user_text(locale, &card.title)),
    };
    if card.lines.is_empty() {
        out.push_str(locale.pick("\nYour matchmaker will tell you more.\n", "\nمشاور شما بیشتر توضیح می‌دهد.\n"));
    } else {
        out.push('\n');
        for (label, value) in &card.lines {
            out.push_str(&format!("• {}: {}\n", esc(label), user_text(locale, value)));
        }
    }
    if awaiting_answer {
        out.push_str(locale.pick(
            "\nWould you like to be introduced? Your answer is shared with your matchmaker only; the other person is told only if you are both interested.",
            "\nمایل به معرفی هستید؟ پاسخ شما فقط با مشاورتان در میان گذاشته می‌شود؛ فقط اگر هر دو علاقه‌مند باشید به طرف مقابل گفته می‌شود.",
        ));
    }
    out
}

/// What a person may know about an introduction. No scores, no internal states, no reasons.
pub fn friendly_status(locale: Locale, status: MatchStatus, my_answer_given: bool, other_name: &str) -> String {
    match status {
        MatchStatus::IntroductionProposed if !my_answer_given => locale.pick("Waiting for your answer", "در انتظار پاسخ شما").to_string(),
        MatchStatus::IntroductionProposed => match locale {
            Locale::En => format!("Waiting for {} to answer", esc(other_name)),
            Locale::Fa => format!("در انتظار پاسخ {}", user_text(locale, other_name)),
        },
        MatchStatus::BothInterested => locale.pick("You are both interested. Your matchmaker will be in touch", "هر دو علاقه‌مندید. مشاورتان با شما تماس می‌گیرد").to_string(),
        MatchStatus::ContactExchanged | MatchStatus::Conversation | MatchStatus::Meeting | MatchStatus::Feedback => locale.pick("In progress", "در جریان").to_string(),
        _ => locale.pick("Finished", "پایان‌یافته").to_string(),
    }
}

pub fn both_interested_text(locale: Locale, hours: u32) -> String {
    match locale {
        Locale::En => format!("You’re both interested. You can talk here anonymously for {hours} hours. Matchmakers can review the conversation."),
        Locale::Fa => format!("هر دو علاقه‌مند هستید. می‌توانید تا {} ساعت اینجا ناشناس گفتگو کنید. مشاوران می‌توانند گفتگو را بررسی کنند.", matchmaking_core::localize_digits(locale, &hours.to_string())),
    }
}

pub fn outcome_prompt_text(locale: Locale) -> String {
    locale
        .pick(
            "You are connected. When you have a moment, tell your matchmaker how it is going using the buttons below.",
            "ارتباط برقرار شد. هر وقت خواستید با دکمه‌های زیر به مشاورتان بگویید کارها چطور پیش می‌رود.",
        )
        .to_string()
}

pub fn not_going_ahead_text(locale: Locale) -> String {
    locale
        .pick(
            "Thank you for your interest. Unfortunately this introduction will not go ahead. Your matchmaker will keep looking for someone who suits you.",
            "از علاقه شما سپاسگزاریم. متأسفانه این معرفی پیش نمی‌رود. مشاورتان به جست‌وجوی فرد مناسب برای شما ادامه می‌دهد.",
        )
        .to_string()
}

pub fn withdrawn_text(locale: Locale) -> String {
    locale
        .pick(
            "Your matchmaker has withdrawn an earlier introduction. Nothing more is needed from you.",
            "مشاور شما یک معرفی قبلی را پس گرفته است. نیازی به اقدام از جانب شما نیست.",
        )
        .to_string()
}

pub fn reminder_intro_text(locale: Locale, card_title: &str) -> String {
    match locale {
        Locale::En => format!("Your matchmaker is waiting for your answer about <b>{}</b>. Use the buttons on the introduction or send /introductions.", esc(card_title)),
        Locale::Fa => format!("مشاورتان منتظر پاسخ شما درباره <b>{}</b> است. با دکمه‌های معرفی پاسخ دهید یا فهرست معرفی‌ها را باز کنید:\n/introductions", user_text(locale, card_title)),
    }
}

pub fn reminder_profile_text(locale: Locale, report: &matchmaking_core::CompletionReport, registry: &FieldRegistry) -> String {
    format!("{}\n\n{}\n\n{}",
        locale.pick("Your profile still needs these updates:", "پروفایل شما هنوز به این اصلاحات نیاز دارد:"),
        completion_issue_list(report, registry, locale),
        locale.pick("Send /menu to continue.", "برای ادامه: /menu"),
    )
}

pub fn info_request_text(locale: Locale, text: &str) -> String {
    match locale {
        Locale::En => format!("<b>Your matchmaker asks:</b>\n{}\n\nJust reply here.", esc(text)),
        Locale::Fa => format!("<b>مشاور شما می‌پرسد:</b>\n{}\n\nکافی است همین‌جا پاسخ دهید.", user_text(locale, text)),
    }
}

pub fn questionnaire_assigned_text(locale: Locale, name: &str) -> String {
    match locale {
        Locale::En => format!("Your matchmaker would like you to answer a short questionnaire: <b>{}</b>. Send /questionnaires to start; you can stop and continue later.", esc(name)),
        Locale::Fa => format!("مشاور شما از شما می‌خواهد به یک پرسشنامهٔ کوتاه پاسخ دهید: <b>{}</b>. می‌توانید هر زمان متوقف شوید و بعداً ادامه دهید. برای شروع:\n/questionnaires", user_text(locale, name)),
    }
}

pub fn matchmaker_message_text(locale: Locale, text: &str) -> String {
    format!("<b>{}</b>\n{}", locale.pick("Message from your matchmaker", "پیام از مشاور شما"), user_text(locale, text))
}

/// Telegram HTML to plain text, for showing the matchmaker exactly what was (or will be) sent.
pub fn plain(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}
#[derive(Clone, Copy)]
#[allow(dead_code)]
pub(super) enum StaleKind {
    Unlinked,
    Preference,
    Button,
    Question,
    Introduction,
    Questionnaire,
    Chat,
    Unauthorized,
}

pub(super) fn closed_introduction_status(loc: Locale, status: MatchStatus) -> String {
    format!("{}: {}", loc.pick("Introduction status", "وضعیت معرفی"), status.label_for(loc))
}

pub(super) fn stale(kind: StaleKind, loc: Locale) -> (&'static str, &'static str, super::types::Keyboard) {
    use super::types::button;
    crate::runtime::metrics::inc_telegram_stale_callback(match kind {
        StaleKind::Unlinked => "unlinked",
        StaleKind::Preference => "preference",
        StaleKind::Button => "button",
        StaleKind::Question => "question",
        StaleKind::Introduction => "introduction",
        StaleKind::Questionnaire => "questionnaire",
        StaleKind::Chat => "chat",
        StaleKind::Unauthorized => "unauthorized",
    });
    let (text, label, data) = match kind {
        StaleKind::Unlinked => (loc.pick("This chat isn’t connected. Open the invitation from your matchmaker or start registration.", "این گفتگو متصل نیست. دعوت‌نامه مشاور خود را باز کنید یا ثبت‌نام را شروع کنید."), loc.pick("Start registration", "شروع ثبت‌نام"), "reg:start"),
        StaleKind::Preference => (loc.pick("This preference question is no longer open. Open your preferences to continue.", "این پرسش ترجیح دیگر باز نیست. برای ادامه ترجیح‌ها را باز کنید."), loc.pick("Open preferences", "باز کردن ترجیح‌ها"), "home:prefs"),
        StaleKind::Button => (loc.pick("This button is no longer valid. Open the menu to continue.", "این دکمه دیگر معتبر نیست. برای ادامه منو را باز کنید."), loc.pick("Open menu", "باز کردن منو"), "home:menu"),
        StaleKind::Question => (loc.pick("This question is no longer open. Continue editing to see the current question.", "این پرسش دیگر باز نیست. برای دیدن پرسش فعلی به ویرایش ادامه دهید."), loc.pick("Continue editing", "ادامه ویرایش"), "home:edit"),
        StaleKind::Introduction => (loc.pick("This introduction is no longer available. Open your introductions to see what’s available.", "این معرفی دیگر در دسترس نیست. فهرست معرفی‌ها را باز کنید."), loc.pick("Open introductions", "باز کردن معرفی‌ها"), "home:matches"),
        StaleKind::Questionnaire => (loc.pick("This questionnaire is no longer open. Open your questionnaires to see what’s available.", "این پرسشنامه دیگر باز نیست. فهرست پرسشنامه‌ها را باز کنید."), loc.pick("Open questionnaires", "باز کردن پرسشنامه‌ها"), "home:q"),
        StaleKind::Chat => (loc.pick("This chat is no longer open. Open the menu to continue.", "این گفتگو دیگر باز نیست. برای ادامه منو را باز کنید."), loc.pick("Open menu", "باز کردن منو"), "home:menu"),
        StaleKind::Unauthorized => (loc.pick("This button isn’t available to you. Open the menu to continue.", "این دکمه برای شما در دسترس نیست. برای ادامه منو را باز کنید."), loc.pick("Open menu", "باز کردن منو"), "home:menu"),
    };
    (loc.pick("Button unavailable", "دکمه در دسترس نیست"), text, vec![vec![button(label, data)]])
}
