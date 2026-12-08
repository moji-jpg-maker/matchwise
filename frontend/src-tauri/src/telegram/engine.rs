//! The bot's brain: turns a Telegram update into replies. It talks only to the database and returns replies for
//! the caller to deliver, so it can be tested without a network.
//!
//! Rules it enforces:
//! * Only private chats are served. An unlinked chat can do nothing except use an invitation code.
//! * Nothing happens before the person has agreed to the privacy notice.
//! * Callback data is never trusted: every button press is re-checked against the database.
//! * Stored sensitive values are never displayed; scores, rules and other people's data are never shown.

use super::notify;
use super::render;
use super::repo::{self, Link, LinkError, MAX_FAILED_CODES};
use super::types::{button, CallbackQuery, InlineButton, Keyboard, Message, Reply, Update};
use crate::mm::match_commands::set_response_inner;
use crate::mm::photo_repo::{PhotoRepo, PhotoRow, MAX_PHOTOS_PER_PROFILE, MAX_PHOTO_BYTES};
use crate::questionnaires::{repo as qrepo, service as qservice};
use crate::mm::match_repo::{MatchRepo, MatchRow};
use crate::mm::repository::{MmRepository, StoredProfile};
use matchmaking_core::{
    describe_preference_for, first_name_for, first_name_opt, localize_digits, validate_preference_for, Condition, ConditionOp, FieldDef, FieldKind,
    FieldRegistry, Interest, Locale, MatchStatus, Preference, Profile, Provenance, Strength, Value,
};
use serde_json::{json, Value as Json};
use sqlx::SqlitePool;

type R = Result<Vec<Reply>, String>;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

const MAX_TEXT_CHARS: usize = 2000;
const MAX_PREFERENCES: usize = 100;

pub async fn handle_update(pool: &SqlitePool, update: Update) -> R {
    if let Some(cb) = update.callback_query {
        return handle_callback(pool, cb).await;
    }
    if let Some(msg) = update.message {
        return handle_message(pool, msg).await;
    }
    Ok(vec![])
}

/// "/start abc" -> ("start", "abc"); "/help@MyBot" -> ("help", "").
pub(super) fn parse_command(text: &str) -> Option<(String, String)> {
    let rest = text.strip_prefix('/')?;
    let (cmd, arg) = match rest.split_once(char::is_whitespace) {
        Some((c, a)) => (c, a.trim()),
        None => (rest, ""),
    };
    let cmd = cmd.split('@').next().unwrap_or("").to_lowercase();
    Some((cmd, arg.to_string()))
}

fn rows(buttons: Vec<InlineButton>, per_row: usize) -> Keyboard {
    buttons.chunks(per_row).map(|c| c.to_vec()).collect()
}

fn pretty(s: &str) -> String {
    s.replace('_', " ")
}

fn num(loc: Locale, value: impl std::fmt::Display) -> String {
    localize_digits(loc, &value.to_string())
}

fn greeting_name(profile: &Profile, loc: Locale) -> String {
    first_name_opt(profile, true).unwrap_or_else(|| loc.pick("there", "دوست عزیز").to_string())
}

fn normalize_digits(text: &str) -> String {
    text.chars()
        .filter_map(|ch| match ch {
            '۰'..='۹' => char::from_digit(ch as u32 - '۰' as u32, 10),
            '٠'..='٩' => char::from_digit(ch as u32 - '٠' as u32, 10),
            '٫' | ',' => Some('.'),
            '٬' => None,
            other => Some(other),
        })
        .collect()
}

fn parse_number(text: &str) -> Option<f64> {
    normalize_digits(text.trim()).parse::<f64>().ok().filter(|n| n.is_finite())
}

fn is_skip_word(text: &str) -> bool {
    let word = text.trim();
    word.eq_ignore_ascii_case("skip") || word == "رد"
}

fn parse_bool_word(text: &str) -> Option<bool> {
    match text.trim().to_lowercase().as_str() {
        "yes" | "y" | "true" | "1" | "۱" | "بله" | "بلی" | "آره" | "اره" => Some(true),
        "no" | "n" | "false" | "0" | "۰" | "خیر" | "نه" => Some(false),
        _ => None,
    }
}

fn language_keyboard() -> Keyboard {
    vec![vec![button("English", "lang:en"), button("فارسی", "lang:fa")]]
}

/// The image a message carries, ready to be fetched later. `None` means there is nothing we would keep.
struct IncomingImage {
    file_id: String,
    mime: String,
    /// What Telegram says the file weighs, `0` when it did not say.
    size: i64,
}

/// The image to fetch for a message: the largest size of a photo, or an image sent as a document. The file name is
/// dropped either way: it can identify the person, and the format is checked again from the bytes on download.
fn incoming_image(msg: &Message) -> Option<IncomingImage> {
    if let Some(sizes) = msg.photo.as_ref().filter(|s| !s.is_empty()) {
        let largest = sizes.iter().max_by_key(|s| (s.file_size.unwrap_or(0), s.width * s.height, s.width))?;
        // Telegram compresses a photo it delivers as a photo into a JPEG.
        return Some(IncomingImage { file_id: largest.file_id.clone(), mime: "image/jpeg".to_string(), size: largest.file_size.unwrap_or(0) });
    }
    let doc = msg.document.as_ref()?;
    let mime = doc.mime_type.as_deref()?;
    if !matches!(mime, "image/jpeg" | "image/png" | "image/webp") {
        return None;
    }
    Some(IncomingImage { file_id: doc.file_id.clone(), mime: mime.to_string(), size: doc.file_size.unwrap_or(0) })
}

// ------------------------------------------------------------------ messages

async fn handle_message(pool: &SqlitePool, msg: Message) -> R {
    if msg.chat.kind != "private" {
        return Ok(vec![]);
    }
    let chat_id = msg.chat.id;
    let from = match &msg.from {
        Some(u) if !u.is_bot && u.id == chat_id => u.clone(),
        _ => return Ok(vec![]),
    };
    let existing = repo::link_by_chat(pool, chat_id).await.map_err(err)?;
    let loc = existing.as_ref().map_or_else(|| Locale::parse_or_default(from.language_code.as_deref().unwrap_or("")), |link| link.locale);
    // Open registration is the only unauthenticated surface: bound how fast one chat can talk, and drop blocked chats.
    let registering = super::registration::active(pool, chat_id).await.map_err(err)?;
    if (existing.is_none() || registering) && super::registration::throttled(pool, chat_id).await.map_err(err)? {
        return Ok(vec![Reply::text(chat_id, render::too_many_messages_text(loc))]);
    }
    if existing.is_none() && super::registration::is_blocked(pool, chat_id).await.map_err(err)? {
        return Ok(vec![]);
    }
    if msg.photo.is_some() || msg.document.is_some() {
        // A photo is not text: none of the text flow applies to it. An album arrives as one update per photo, so
        // only its first answers — the refusal branches included, since a two-photo album from an unlinked chat
        // should not get two invitations.
        let speak = repo::first_of_album(chat_id, msg.media_group_id.as_deref());
        let reply = match existing {
            None => Reply::text(chat_id, render::unlinked_text(loc)),
            Some(link) if !link.consented => consent_prompt(chat_id, loc),
            Some(link) => return photo_message(pool, &link, &msg, loc, speak).await,
        };
        return Ok(if speak { vec![reply] } else { vec![] });
    }
    let Some(text) = msg.text.as_deref().map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(vec![Reply::text(chat_id, loc.pick("I can only read text messages for now.", "فعلاً فقط پیام‌های متنی را می‌توانم بخوانم."))]);
    };
    if text.chars().count() > MAX_TEXT_CHARS {
        return Ok(vec![Reply::text(
            chat_id,
            loc.pick("That message is too long. Please keep it under 2000 characters.", "این پیام خیلی طولانی است. لطفاً آن را زیر ۲۰۰۰ نویسه نگه دارید."),
        )]);
    }
    match existing {
        None => unlinked(pool, chat_id, from.id, from.username.as_deref(), loc, text).await,
        Some(link) if !link.consented => awaiting_consent(pool, &link, text).await,
        Some(link) => linked(pool, &link, text).await,
    }
}

/// Store a photo sent by someone who is linked and has agreed to the notice, and reply as their matchmaker will.
///
/// Nothing is downloaded here: the row holds the Telegram file id and is `pending` until the downloader fills in
/// the bytes. Captions are ignored: a photo is kept exactly as received.
///
/// An album arrives as one update per photo, and the person should hear about it once. The album's first photo
/// leaves the single line in the inbox, and `speak` says whether this one is the one that gets the reply.
async fn photo_message(pool: &SqlitePool, link: &Link, msg: &Message, loc: Locale, speak: bool) -> R {
    let chat_id = link.chat_id;
    let say = |reply: Reply| -> R { Ok(if speak { vec![reply] } else { vec![] }) };
    let Some(image) = incoming_image(msg) else {
        return say(Reply::text(chat_id, render::only_photos_text(loc)));
    };
    if image.size > MAX_PHOTO_BYTES as i64 {
        return say(Reply::text(chat_id, render::photo_too_large_text(loc)));
    }
    // A resend of a photo that is already on the profile changes nothing, so it is neither counted nor answered
    // with the limit message.
    let already: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM mm_profile_photos WHERE profile_id = ? AND telegram_file_id = ?)")
        .bind(&link.profile_id).bind(&image.file_id).fetch_one(pool).await.map_err(err)?;
    if !already {
        let photo = PhotoRow {
            id: uuid::Uuid::new_v4().to_string(),
            profile_id: link.profile_id.clone(),
            stored_name: None,
            original_name: None,
            mime: image.mime,
            size_bytes: image.size,
            sha256: None, // filled in when the downloader has the bytes
            position: 0,  // the repo assigns the next free slot
            source: "telegram".to_string(),
            status: "pending".to_string(),
            telegram_file_id: Some(image.file_id),
            download_attempts: 0,
            created_at: repo::now_str(),
        };
        // `append` reads the count and the next slot in one transaction, so it is also what enforces the limit.
        if PhotoRepo::append(pool, &photo).await.map_err(err)?.is_none() {
            return say(Reply::text(chat_id, render::photo_limit_text(loc, MAX_PHOTOS_PER_PROFILE as u32)));
        }
        MmRepository::audit(pool, "telegram_photo", "profile", &link.profile_id, Some("1 photo")).await;
        // The inbox shows one line per album, not one per photo, and only for a photo that was kept.
        if repo::first_kept_of_album(chat_id, msg.media_group_id.as_deref()) {
            repo::add_message(pool, &link.profile_id, "in", render::photo_inbox_marker(), None).await.map_err(err)?;
        }
    }
    say(Reply::text(chat_id, render::photo_received_text(loc)))
}

fn consent_prompt(chat_id: i64, loc: Locale) -> Reply {
    Reply::with_keyboard(
        chat_id,
        render::consent_text(loc),
        vec![vec![button(loc.pick("I agree", "موافقم"), "consent:y"), button(loc.pick("No thanks", "نه، ممنون"), "consent:n")]],
    )
}

async fn unlinked(pool: &SqlitePool, chat_id: i64, user_id: i64, username: Option<&str>, loc: Locale, text: &str) -> R {
    match parse_command(text) {
        Some((cmd, arg)) if cmd == "start" && !arg.is_empty() => {
            if repo::failed_attempts_last_hour(pool, chat_id).await.map_err(err)? >= MAX_FAILED_CODES {
                return Ok(vec![Reply::text(chat_id, render::too_many_attempts_text(loc))]);
            }
            match repo::redeem_invite(pool, &arg).await.map_err(err)? {
                Err(_) => {
                    // The same message for every failure: do not reveal whether a code exists or was used.
                    repo::record_failed_attempt(pool, chat_id).await.map_err(err)?;
                    Ok(vec![Reply::text(chat_id, render::invalid_code_text(loc))])
                }
                Ok(profile_id) => match repo::create_link(pool, &profile_id, chat_id, user_id, username, loc).await {
                    Ok(()) => Ok(vec![consent_prompt(chat_id, loc)]),
                    Err(LinkError::ProfileHasChat) => Ok(vec![Reply::text(
                        chat_id,
                        loc.pick(
                            "This profile is already linked to a Telegram account. Please ask your matchmaker for help.",
                            "این پروفایل از قبل به یک حساب تلگرام متصل شده است. لطفاً از مشاور خود کمک بخواهید.",
                        ),
                    )]),
                    Err(LinkError::ChatHasProfile) => Ok(vec![Reply::text(chat_id, loc.pick("This chat is already linked to a profile.", "این گفتگو از قبل به یک پروفایل متصل شده است."))]),
                    Err(LinkError::Db(e)) => Err(e),
                },
            }
        }
        Some((cmd, arg)) if cmd == "start" && arg.is_empty() => {
            if super::registration::enabled(pool).await.map_err(err)? {
                super::registration::start(pool, chat_id, user_id, username, loc).await
            } else {
                Ok(vec![Reply::text(chat_id, render::unlinked_text(loc))])
            }
        }
        Some((cmd, _)) if cmd == "help" => Ok(vec![Reply::text(chat_id, render::help_text(loc))]),
        _ => Ok(vec![Reply::text(chat_id, render::unlinked_text(loc))]),
    }
}

async fn awaiting_consent(pool: &SqlitePool, link: &Link, text: &str) -> R {
    let chat_id = link.chat_id;
    if let Some((cmd, _)) = parse_command(text) {
        if cmd == "stop" || cmd == "unlink" {
            repo::delete_link(pool, &link.profile_id).await.map_err(err)?;
            return Ok(vec![Reply::text(chat_id, render::consent_declined_text(link.locale))]);
        }
        if cmd == "language" {
            return Ok(vec![Reply::with_keyboard(chat_id, render::language_prompt_text(), language_keyboard())]);
        }
    }
    Ok(vec![consent_prompt(chat_id, link.locale)])
}

async fn load_profile(pool: &SqlitePool, id: &str) -> Result<StoredProfile, String> {
    MmRepository::get_profile(pool, id).await.map_err(err)?.ok_or_else(|| "Profile not found".to_string())
}

async fn linked(pool: &SqlitePool, link: &Link, text: &str) -> R {
    let chat_id = link.chat_id;
    if let Some((cmd, arg)) = parse_command(text) {
        // `/start` mid-registration must not wipe the wizard: it resumes it instead.
        let resuming = cmd == "start" && super::registration::active(pool, chat_id).await.map_err(err)?;
        if cmd != "cancel" && !resuming {
            repo::clear_state(pool, chat_id).await.map_err(err)?;
        }
        return command(pool, link, &cmd, &arg).await;
    }
    if let Some(state) = repo::get_state(pool, chat_id).await.map_err(err)? {
        return flow_text(pool, link, state, text).await;
    }
    // Free text: it goes to the matchmaker.
    repo::add_message(pool, &link.profile_id, "in", text, None).await.map_err(err)?;
    // And, when the reply step is on and the AI gate is open, the agent may look at it as quoted untrusted data.
    // A queuing problem must never lose the message the matchmaker already has.
    if let Err(e) = crate::agent::note_inbound(pool, &link.profile_id, text).await {
        log::warn!("could not queue an inbound reply for the assistant: {e}");
    }
    Ok(vec![Reply::text(chat_id, link.locale.pick("Thank you. I have passed your message to your matchmaker.", "ممنون. پیام شما را به مشاورتان رساندم."))])
}

async fn command(pool: &SqlitePool, link: &Link, cmd: &str, arg: &str) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    match cmd {
        "start" => {
            // A registration in progress keeps its place; anything else gets the ordinary welcome.
            if super::registration::active(pool, chat_id).await.map_err(err)? {
                return super::registration::resume(pool, link).await;
            }
            let p = load_profile(pool, &link.profile_id).await?;
            Ok(vec![Reply::text(chat_id, render::welcome_text(loc, &greeting_name(&p.profile, loc)))])
        }
        "help" => Ok(vec![Reply::text(chat_id, render::help_text(loc))]),
        "language" => Ok(vec![Reply::with_keyboard(chat_id, render::language_prompt_text(), language_keyboard())]),
        "cancel" => {
            repo::clear_state(pool, chat_id).await.map_err(err)?;
            Ok(vec![Reply::text(chat_id, loc.pick("Okay, cancelled.", "باشه، لغو شد."))])
        }
        "profile" => {
            let reg = MmRepository::registry(pool).await.map_err(err)?;
            let p = load_profile(pool, &link.profile_id).await?;
            Ok(vec![Reply::text(chat_id, render::profile_summary(loc, &p.profile, &reg))])
        }
        "edit" => start_edit(pool, link).await,
        "preferences" => show_preferences(pool, link).await,
        "matches" => show_matches(pool, link).await,
        "questionnaires" => show_questionnaires(pool, link).await,
        "match" => open_match_by_number(pool, link, arg).await,
        "status" => show_status(pool, link).await,
        "settings" => show_settings(link),
        "stop" => {
            if super::registration::active(pool, chat_id).await.map_err(err)? {
                return super::registration::stop(pool, link).await;
            }
            repo::set_notifications(pool, &link.profile_id, false).await.map_err(err)?;
            Ok(vec![Reply::text(
                chat_id,
                loc.pick(
                    "I will not send you notifications any more. Send /resume to turn them back on. You can still use the commands.",
                    "دیگر برایتان اعلان نمی‌فرستم. برای روشن کردن دوباره، /resume را بفرستید. هنوز می‌توانید از دستورها استفاده کنید.",
                ),
            )])
        }
        "resume" => {
            repo::set_notifications(pool, &link.profile_id, true).await.map_err(err)?;
            Ok(vec![Reply::text(chat_id, loc.pick("Notifications are on again.", "اعلان‌ها دوباره روشن شد."))])
        }
        "unlink" => Ok(vec![Reply::with_keyboard(
            chat_id,
            loc.pick(
                "Unlink this chat from your profile? You will stop receiving messages here. Your profile stays with your matchmaker.",
                "این گفتگو از پروفایل شما جدا شود؟ دیگر اینجا پیامی دریافت نمی‌کنید. پروفایل شما نزد مشاورتان می‌ماند.",
            ),
            vec![vec![button(loc.pick("Yes, unlink", "بله، جدا شود"), "unlink:y"), button(loc.pick("Keep", "نگه دار"), "unlink:n")]],
        )]),
        "forget" => Ok(vec![Reply::with_keyboard(
            chat_id,
            loc.pick(
                "Ask your matchmaker to delete all your data? They will be notified of your request and can complete it in the app.",
                "از مشاورتان بخواهید همه داده‌های شما را حذف کند؟ درخواست شما به او اطلاع داده می‌شود و می‌تواند آن را در برنامه انجام دهد.",
            ),
            vec![vec![button(loc.pick("Yes, delete my data", "بله، داده‌هایم حذف شود"), "forget:y"), button(loc.pick("Keep", "نگه دار"), "forget:n")]],
        )]),
        _ => Ok(vec![Reply::text(chat_id, loc.pick("I did not understand that. Send /help to see what I can do.", "متوجه نشدم. برای دیدن کارهایی که می‌توانم انجام دهم، /help را بفرستید."))]),
    }
}

fn show_settings(link: &Link) -> R {
    let loc = link.locale;
    let on = link.notifications_enabled;
    let kb = vec![
        vec![if on {
            button(loc.pick("Turn notifications off", "خاموش کردن اعلان‌ها"), "set:n:off")
        } else {
            button(loc.pick("Turn notifications on", "روشن کردن اعلان‌ها"), "set:n:on")
        }],
        vec![button(loc.pick("Language", "زبان"), "set:lang")],
        vec![button(loc.pick("Unlink this chat", "جدا کردن این گفتگو"), "set:unlink"), button(loc.pick("Delete my data", "حذف داده‌های من"), "set:forget")],
    ];
    let state = if on { loc.pick("on", "روشن") } else { loc.pick("off", "خاموش") };
    let text = match loc {
        Locale::En => format!("<b>Settings</b>\nNotifications: {state}\n\nMessages here pass through Telegram. Your matchmaker can see everything you send."),
        Locale::Fa => format!("<b>تنظیمات</b>\nاعلان‌ها: {state}\n\nپیام‌های اینجا از طریق تلگرام می‌گذرند. مشاور شما همه آنچه را می‌فرستید می‌بیند."),
    };
    Ok(vec![Reply::with_keyboard(link.chat_id, text, kb)])
}

// ------------------------------------------------------------------ introductions

const VISIBLE: [MatchStatus; 6] = [
    MatchStatus::IntroductionProposed,
    MatchStatus::BothInterested,
    MatchStatus::ContactExchanged,
    MatchStatus::Conversation,
    MatchStatus::Meeting,
    MatchStatus::Feedback,
];

/// Introductions this person can see: only pairs the matchmaker has actually introduced to them, oldest first.
async fn visible_matches(pool: &SqlitePool, profile_id: &str) -> Result<Vec<MatchRow>, String> {
    let mut v: Vec<MatchRow> = MatchRepo::list(pool)
        .await
        .map_err(err)?
        .into_iter()
        .map(|(m, _)| m)
        .filter(|m| (m.profile_a == profile_id || m.profile_b == profile_id) && VISIBLE.contains(&m.status))
        .collect();
    v.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    Ok(v)
}

fn my_side(m: &MatchRow, me: &str) -> (&'static str, Interest, String) {
    if m.profile_a == me { ("a", m.a_response, m.profile_b.clone()) } else { ("b", m.b_response, m.profile_a.clone()) }
}

async fn other_name(pool: &SqlitePool, other_id: &str, loc: Locale) -> Result<String, String> {
    let p = load_profile(pool, other_id).await?;
    Ok(first_name_for(&p.profile, repo::show_first_name(pool).await.map_err(err)?, loc))
}

async fn show_matches(pool: &SqlitePool, link: &Link) -> R {
    let loc = link.locale;
    let ms = visible_matches(pool, &link.profile_id).await?;
    if ms.is_empty() {
        return Ok(vec![Reply::text(link.chat_id, loc.pick("You have no introductions at the moment.", "فعلاً معرفی‌ای ندارید."))]);
    }
    let mut text = String::from(loc.pick("<b>Your introductions</b>\n", "<b>معرفی‌های شما</b>\n"));
    let mut buttons = vec![];
    for (i, m) in ms.iter().enumerate() {
        let (_, mine, other) = my_side(m, &link.profile_id);
        let name = other_name(pool, &other, link.locale).await?;
        text.push_str(&format!("{}. {} - {}\n", num(loc, i + 1), render::user_text(loc, &name), render::friendly_status(loc, m.status, mine != Interest::Unknown, &name)));
        buttons.push(button(format!("{} {}", loc.pick("Open", "باز کردن"), num(loc, i + 1)), format!("match:open:{}", m.id)));
    }
    Ok(vec![Reply::with_keyboard(link.chat_id, text, rows(buttons, 3))])
}

async fn open_match_by_number(pool: &SqlitePool, link: &Link, arg: &str) -> R {
    let ms = visible_matches(pool, &link.profile_id).await?;
    match arg.trim().parse::<usize>().ok().and_then(|n| n.checked_sub(1)).and_then(|i| ms.get(i)) {
        Some(m) => open_match(pool, link, m).await,
        None => Ok(vec![Reply::text(
            link.chat_id,
            link.locale.pick(
                "Send /matches to see your introductions, then /match followed by a number.",
                "برای دیدن معرفی‌هایتان /matches را بفرستید، سپس /match و بعد از آن یک عدد.",
            ),
        )]),
    }
}

async fn open_match(pool: &SqlitePool, link: &Link, m: &MatchRow) -> R {
    let loc = link.locale;
    let (_, mine, other) = my_side(m, &link.profile_id);
    let other_p = load_profile(pool, &other).await?;
    let card = notify::card_for(pool, &other_p, loc).await?;
    let awaiting = m.status == MatchStatus::IntroductionProposed && mine == Interest::Unknown;
    let mut text = render::introduction_text(loc, &card, awaiting);
    if !awaiting {
        text.push_str(&format!("\n{}: {}", loc.pick("Status", "وضعیت"), render::friendly_status(loc, m.status, mine != Interest::Unknown, &card.title)));
    }
    Ok(vec![if awaiting { Reply::with_keyboard(link.chat_id, text, notify::intro_keyboard(loc, &m.id)) } else { Reply::text(link.chat_id, text) }])
}

async fn show_status(pool: &SqlitePool, link: &Link) -> R {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let p = load_profile(pool, &link.profile_id).await?;
    let loc = link.locale;
    let mut text = String::from(loc.pick("<b>Status</b>\n", "<b>وضعیت</b>\n"));
    let ctx = completion_ctx(pool, &link.profile_id).await?;
    match p.profile.completion_report(&reg, &ctx).completeness {
        Some(c) if c < 1.0 => {
            let percent = num(loc, (c * 100.0).round());
            text.push_str(&match loc {
                Locale::En => format!("Profile: {percent}% complete (send /edit to finish)\n"),
                Locale::Fa => format!("پروفایل: {percent}٪ کامل است (برای تکمیل /edit را بفرستید)\n"),
            });
        }
        _ => text.push_str(loc.pick("Profile: complete\n", "پروفایل: کامل است\n")),
    }
    let ms = visible_matches(pool, &link.profile_id).await?;
    if ms.is_empty() {
        text.push_str(loc.pick("Introductions: none at the moment\n", "معرفی‌ها: فعلاً ندارید\n"));
    }
    for (i, m) in ms.iter().enumerate() {
        let (_, mine, other) = my_side(m, &link.profile_id);
        let name = other_name(pool, &other, link.locale).await?;
        text.push_str(&format!("{}. {} - {}\n", num(loc, i + 1), render::user_text(loc, &name), render::friendly_status(loc, m.status, mine != Interest::Unknown, &name)));
    }
    let state = if link.notifications_enabled { loc.pick("on", "روشن") } else { loc.pick("off", "خاموش") };
    text.push_str(&format!("{}: {}", loc.pick("Notifications", "اعلان‌ها"), state));
    Ok(vec![Reply::text(link.chat_id, text)])
}

// ------------------------------------------------------------------ questionnaires

async fn show_questionnaires(pool: &SqlitePool, link: &Link) -> R {
    let loc = link.locale;
    let open = qrepo::open_responses(pool, &link.profile_id).await.map_err(err)?;
    if open.is_empty() {
        return Ok(vec![Reply::text(
            link.chat_id,
            loc.pick(
                "You have no questionnaires waiting. Your matchmaker will tell you if there is one.",
                "پرسشنامه‌ای در انتظار شما نیست. اگر پرسشنامه‌ای باشد مشاورتان خبر می‌دهد.",
            ),
        )]);
    }
    let mut text = String::from(loc.pick(
        "<b>Questionnaires</b>\nThere are no right or wrong answers. You can stop at any time and continue later with /questionnaires.\n",
        "<b>پرسشنامه‌ها</b>\nپاسخ درست یا غلط وجود ندارد. هر زمان بخواهید می‌توانید متوقف شوید و بعداً با /questionnaires ادامه دهید.\n",
    ));
    let mut buttons = vec![];
    for r in &open {
        let inst = qservice::instrument_for(pool, r).await?;
        let progress = match loc {
            Locale::En => format!("{} of {} answered", r.answers.len(), inst.items.len()),
            Locale::Fa => format!("{} از {} پاسخ داده شده", num(loc, r.answers.len()), num(loc, inst.items.len())),
        };
        text.push_str(&format!("• {} ({})\n", render::user_text(loc, &inst.name), progress));
        let verb = if r.answers.is_empty() { loc.pick("Start", "شروع") } else { loc.pick("Continue", "ادامه") };
        buttons.push(button(format!("{}: {}", verb, inst.name), format!("q:start:{}", r.id)));
    }
    Ok(vec![Reply::with_keyboard(link.chat_id, text, buttons.into_iter().map(|b| vec![b]).collect())])
}

/// The next unanswered question as a message with one button per scale point.
async fn ask_question(pool: &SqlitePool, chat_id: i64, loc: Locale, r: &qrepo::ResponseRow) -> R {
    let inst = qservice::instrument_for(pool, r).await?;
    let Some((idx, item)) = matchmaking_core::next_item(&inst, &r.answers) else {
        return Ok(vec![Reply::text(chat_id, loc.pick("You have answered every question. Thank you!", "به همه پرسش‌ها پاسخ دادید. ممنون!"))]);
    };
    let position = match loc {
        Locale::En => format!("Question {} of {}", idx + 1, inst.items.len()),
        Locale::Fa => format!("پرسش {} از {}", num(loc, idx + 1), num(loc, inst.items.len())),
    };
    let mut text = format!("<b>{}</b>\n{}\n\n{}\n\n", render::user_text(loc, &inst.name), position, render::user_text(loc, &item.text));
    for (n, label) in inst.scale.labels.iter().enumerate() {
        text.push_str(&format!("{} = {}\n", num(loc, inst.scale.min + n as i32), render::user_text(loc, label)));
    }
    let buttons: Vec<InlineButton> = (inst.scale.min..=inst.scale.max).map(|v| button(num(loc, v), format!("q:a:{}:{}:{}", r.id, idx, v))).collect();
    Ok(vec![Reply::with_keyboard(chat_id, text, vec![buttons])])
}

async fn questionnaire_callback(pool: &SqlitePool, link: &Link, cb_id: &str, rest: &str, message_id: Option<i64>) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    let invalid = loc.pick("This button is no longer valid.", "این دکمه دیگر معتبر نیست.");
    let mut parts = rest.split(':');
    let (kind, id) = (parts.next().unwrap_or(""), parts.next().and_then(|v| v.parse::<i64>().ok()));
    let Some(id) = id else { return Ok(vec![toast(cb_id, invalid)]) };
    // Never trust the button: the response must exist, belong to this person and still be open.
    let Some(r) = qrepo::get_response(pool, id).await.map_err(err)?.filter(|r| r.profile_id == link.profile_id && r.status != "complete") else {
        return Ok(vec![toast(cb_id, loc.pick("This questionnaire is no longer open.", "این پرسشنامه دیگر باز نیست."))]);
    };
    let clear = message_id.map(|mid| Reply::EditMarkup { chat_id, message_id: mid, keyboard: None });
    match kind {
        "start" => {
            let mut out = vec![done(cb_id)];
            out.extend(ask_question(pool, chat_id, loc, &r).await?);
            Ok(out)
        }
        "a" => {
            let (Some(idx), Some(val)) = (parts.next().and_then(|v| v.parse::<usize>().ok()), parts.next().and_then(|v| v.parse::<i32>().ok())) else {
                return Ok(vec![toast(cb_id, invalid)]);
            };
            let inst = qservice::instrument_for(pool, &r).await?;
            // The tapped question must be the one currently waiting: a second tap or an old message changes nothing.
            let current = matchmaking_core::next_item(&inst, &r.answers);
            let Some((cur_idx, item)) = current.filter(|(i, _)| *i == idx) else {
                let mut out = vec![toast(cb_id, loc.pick("That question has already been answered.", "به این پرسش قبلاً پاسخ داده شده است."))];
                out.extend(clear);
                return Ok(out);
            };
            let item_id = item.id.clone();
            let _ = cur_idx;
            let outcome = match qservice::record_answer_for(pool, id, &item_id, val, loc).await {
                Ok(o) => o,
                Err(e) => return Ok(vec![toast(cb_id, &e)]),
            };
            let mut out = vec![done(cb_id)];
            out.extend(clear);
            if outcome.completed {
                // Scores are not shown here: they are for the matchmaker, who can put them in context.
                out.push(Reply::text(
                    chat_id,
                    loc.pick(
                        "Thank you, you have finished this questionnaire. Your matchmaker will go through the results with you.",
                        "ممنون، این پرسشنامه را تمام کردید. مشاورتان نتایج را همراه شما مرور می‌کند.",
                    ),
                ));
            } else {
                let fresh = qrepo::get_response(pool, id).await.map_err(err)?.ok_or("Response not found")?;
                out.extend(ask_question(pool, chat_id, loc, &fresh).await?);
            }
            Ok(out)
        }
        _ => Ok(vec![toast(cb_id, invalid)]),
    }
}

// ------------------------------------------------------------------ editing the profile

/// What the bot may collect from a candidate: everything except Big Five scores and runtime
/// questionnaire score fields (sensitive numeric fields). Child records are collected by the
/// staged editor, not as a single free-text answer.
pub(super) fn editable(def: &FieldDef) -> bool {
    !def.key.starts_with("big5_") && !(def.sensitive && matches!(def.kind, FieldKind::Number))
}

/// Big Five applicability for one profile, from any questionnaire response targeting a Big Five field.
pub(super) async fn completion_ctx(pool: &SqlitePool, profile_id: &str) -> Result<matchmaking_core::CompletionContext, String> {
    let ids = MmRepository::big5_applicable_profile_ids(pool).await.map_err(err)?;
    Ok(matchmaking_core::CompletionContext { big5_applies: ids.contains(profile_id) })
}

/// Required fields that still need work, in registry order, filtered to what the bot can edit.
pub(super) fn editable_queue(profile: &Profile, reg: &FieldRegistry, ctx: &matchmaking_core::CompletionContext) -> Vec<String> {
    let report = profile.completion_report(reg, ctx);
    let mut seen = std::collections::BTreeSet::new();
    let mut out = vec![];
    for issue in report.issues {
        if seen.insert(issue.field.clone()) && reg.get(&issue.field).map_or(false, editable) {
            out.push(issue.field);
        }
    }
    out
}

fn child_state(flow: &str, queue: Vec<String>, rows: &[std::collections::BTreeMap<String, Value>], row: usize, sub: usize, count: usize) -> Json {
    json!({
        "flow": flow,
        "queue": queue,
        "current": "children",
        "child": {
            "rows": serde_json::to_value(rows).unwrap_or(Json::Null),
            "row": row,
            "sub": sub,
            "count": count,
        }
    })
}

fn ask_child_field(chat_id: i64, loc: Locale, parent: &FieldDef, sub: &FieldDef, row_idx: usize, count: usize) -> Reply {
    let mut text = format!("<b>{}</b>\n", render::esc(parent.label_for(loc)));
    text.push_str(&match loc {
        Locale::En => format!("Child {} of {}\n", row_idx + 1, count),
        Locale::Fa => format!("فرزند {} از {}\n", num(loc, row_idx + 1), num(loc, count)),
    });
    text.push_str(&format!("<b>{}</b>\n", render::esc(sub.label_for(loc))));
    match &sub.kind {
        FieldKind::Choice(opts) => {
            text.push_str(loc.pick("Choose one:", "یکی را انتخاب کنید:"));
            let kb = rows(opts.iter().enumerate().map(|(i, o)| button(pretty(o), format!("edit:c:{i}"))).collect(), 2);
            Reply::with_keyboard(chat_id, text, kb)
        }
        FieldKind::Bool => Reply::with_keyboard(
            chat_id,
            format!("{text}{}", loc.pick("Yes or no?", "بله یا خیر؟")),
            vec![vec![button(loc.pick("Yes", "بله"), "edit:b:1"), button(loc.pick("No", "خیر"), "edit:b:0")]],
        ),
        FieldKind::Number => Reply::with_keyboard(chat_id, format!("{text}{}", loc.pick("Send a number.", "یک عدد بفرستید.")), vec![]),
        _ => {
            let mut kb = vec![];
            if sub.key == "notes" {
                kb.push(vec![button(not_applicable_phrase(loc), "edit:na")]);
            }
            Reply::with_keyboard(chat_id, format!("{text}{}", loc.pick("Type your answer.", "پاسخ خود را بنویسید.")), kb)
        }
    }
}

/// Begin the staged child-record editor: collect exactly `children_count` complete rows.
async fn start_child_editor(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, flow: &str, queue: Vec<String>) -> R {
    let def = reg.get("children").ok_or("children field missing")?.clone();
    let FieldKind::Records(subs) = &def.kind else { return Ok(vec![]) };
    let p = load_profile(pool, &link.profile_id).await?;
    let count = match p.profile.get("children_count") {
        Some(Value::Num(n)) if n.is_finite() && *n >= 0.0 && n.fract() == 0.0 => *n as usize,
        _ => 0,
    };
    let mut rows: Vec<std::collections::BTreeMap<String, Value>> = match p.profile.get("children") {
        Some(Value::Records(r)) => r.clone(),
        _ => vec![],
    };
    rows.resize(count, std::collections::BTreeMap::new());
    if count == 0 || subs.is_empty() {
        return advance_after_child(pool, link, reg, flow, queue, vec![]).await;
    }
    repo::set_state(pool, link.chat_id, &child_state(flow, queue, &rows, 0, 0, count)).await.map_err(err)?;
    Ok(vec![ask_child_field(link.chat_id, link.locale, &def, &subs[0], 0, count)])
}

/// Record one child sub-field value, then ask the next sub-field or finish the editor.
async fn apply_child_value(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, mut st: Json, value: Value) -> R {
    let def = reg.get("children").ok_or("children field missing")?.clone();
    let FieldKind::Records(subs) = &def.kind else { return Ok(vec![]) };
    let mut rows: Vec<std::collections::BTreeMap<String, Value>> =
        st["child"]["rows"].as_array().map(|a| a.iter().filter_map(|v| serde_json::from_value(v.clone()).ok()).collect()).unwrap_or_default();
    let row = st["child"]["row"].as_u64().unwrap_or(0) as usize;
    let sub = st["child"]["sub"].as_u64().unwrap_or(0) as usize;
    let count = st["child"]["count"].as_u64().unwrap_or(0) as usize;
    if let (Some(r), Some(sd)) = (rows.get_mut(row), subs.get(sub)) {
        r.insert(sd.key.clone(), value);
    }
    let mut next_row = row;
    let mut next_sub = sub + 1;
    if next_sub >= subs.len() {
        next_row += 1;
        next_sub = 0;
    }
    if next_row >= count {
        return finish_child_editor(pool, link, reg, st, rows).await;
    }
    st["child"]["rows"] = serde_json::to_value(&rows).unwrap_or(Json::Null);
    st["child"]["row"] = json!(next_row);
    st["child"]["sub"] = json!(next_sub);
    repo::set_state(pool, link.chat_id, &st).await.map_err(err)?;
    let mut out = vec![Reply::text(link.chat_id, link.locale.pick("Saved.", "ذخیره شد."))];
    out.push(ask_child_field(link.chat_id, link.locale, &def, &subs[next_sub], next_row, count));
    Ok(out)
}

/// Save all collected child rows atomically and continue the queue.
async fn finish_child_editor(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, st: Json, rows: Vec<std::collections::BTreeMap<String, Value>>) -> R {
    let def = reg.get("children").cloned().ok_or("children field missing")?;
    let FieldKind::Records(subs) = &def.kind else { return Ok(vec![]) };
    for (i, row) in rows.iter().enumerate() {
        for sd in subs {
            if !row.contains_key(&sd.key) {
                return Ok(vec![Reply::text(
                    link.chat_id,
                    match link.locale {
                        Locale::En => format!("Child {} still needs {}.", i + 1, sd.label),
                        Locale::Fa => format!("فرزند {} هنوز به «{}» نیاز دارد.", num(link.locale, i + 1), sd.label_fa.as_deref().unwrap_or(&sd.label)),
                    },
                )]);
            }
        }
    }
    let value = Value::Records(rows);
    if let Err(e) = reg.validate_value_for("children", &value, link.locale) {
        return Ok(vec![Reply::text(link.chat_id, format!("{} {}", link.locale.pick("That does not look right:", "این درست به نظر نمی‌رسد:"), render::esc(&e)))]);
    }
    let mut p = load_profile(pool, &link.profile_id).await?;
    let actor = edit_actor(pool, link.chat_id).await?;
    if !p.profile.set("children", value, Provenance::User) {
        return Ok(vec![Reply::text(link.chat_id, link.locale.pick("Your matchmaker has already filled this in, so only they can change it.", "مشاورتان قبلاً این را پر کرده است، پس فقط او می‌تواند آن را تغییر دهد."))]);
    }
    MmRepository::update_profile_data(pool, &p.profile).await.map_err(err)?;
    MmRepository::audit_as(pool, actor, "update", "profile", &link.profile_id, Some("children")).await;
    let flow = state_str(&st, "flow").unwrap_or_else(|| "edit".to_string());
    let queue = state_list(&st, "queue");
    let out = vec![Reply::text(link.chat_id, link.locale.pick("Saved.", "ذخیره شد."))];
    advance_after_child(pool, link, reg, &flow, queue, out).await
}

async fn advance_after_child(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, flow: &str, mut queue: Vec<String>, out: Vec<Reply>) -> R {
    if queue.first().map(|k| k == "children").unwrap_or(false) {
        queue.remove(0);
    }
    if flow == "register" {
        Box::pin(super::registration::next_question(pool, link, reg, queue, out)).await
    } else {
        Box::pin(continue_edit_queue(pool, link, reg, queue, out)).await
    }
}

async fn child_text(pool: &SqlitePool, link: &Link, st: Json, text: &str) -> R {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let def = reg.get("children").cloned().ok_or("children field missing")?;
    let FieldKind::Records(subs) = &def.kind else { return Ok(vec![]) };
    let sub = st["child"]["sub"].as_u64().unwrap_or(0) as usize;
    let row = st["child"]["row"].as_u64().unwrap_or(0) as usize;
    let count = st["child"]["count"].as_u64().unwrap_or(0) as usize;
    let Some(sd) = subs.get(sub) else { return Ok(vec![]) };
    let Some(value) = parse_typed(sd, text) else {
        return Ok(vec![Reply::text(link.chat_id, link.locale.pick("I could not read that.", "نتوانستم این را بخوانم.")), ask_child_field(link.chat_id, link.locale, &def, sd, row, count)]);
    };
    apply_child_value(pool, link, &reg, st, value).await
}

async fn child_callback(pool: &SqlitePool, link: &Link, cb_id: &str, rest: &str, st: Json, mut out: Vec<Reply>) -> R {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let def = reg.get("children").cloned().ok_or("children field missing")?;
    let FieldKind::Records(subs) = &def.kind else { return Ok(out) };
    let sub = st["child"]["sub"].as_u64().unwrap_or(0) as usize;
    let Some(sd) = subs.get(sub) else { return Ok(out) };
    let value: Option<Value> = match (rest.split_once(':'), &sd.kind) {
        (Some(("c", i)), FieldKind::Choice(opts)) => i.parse::<usize>().ok().and_then(|i| opts.get(i)).map(|o| Value::Text(o.clone())),
        (Some(("b", v)), FieldKind::Bool) => Some(Value::Bool(v == "1")),
        _ if rest == "na" && matches!(sd.kind, FieldKind::Text) => Some(Value::Text(not_applicable_phrase(link.locale).to_string())),
        _ => None,
    };
    let Some(value) = value else {
        out.push(Reply::text(link.chat_id, link.locale.pick("Please answer with the buttons.", "لطفاً با دکمه‌ها پاسخ دهید.")));
        return Ok(out);
    };
    let _ = cb_id;
    out.extend(apply_child_value(pool, link, &reg, st, value).await?);
    Ok(out)
}

/// If the next queued field is the children records group, start the staged editor instead of asking it as text.
pub(super) async fn maybe_start_children(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, flow: &str, queue: &[String]) -> Result<Option<Vec<Reply>>, String> {
    let Some(next) = queue.first() else { return Ok(None) };
    let Some(def) = reg.get(next) else { return Ok(None) };
    if !matches!(def.kind, FieldKind::Records(_)) {
        return Ok(None);
    }
    Ok(Some(start_child_editor(pool, link, reg, flow, queue.to_vec()).await?))
}

async fn start_edit(pool: &SqlitePool, link: &Link) -> R {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let p = load_profile(pool, &link.profile_id).await?;
    let ctx = completion_ctx(pool, &link.profile_id).await?;
    let queue = editable_queue(&p.profile, &reg, &ctx);
    let intro = Reply::text(
        link.chat_id,
        link.locale.pick(
            "Let's complete your profile. You can skip any question, or send /cancel to stop.",
            "بیایید پروفایل شما را کامل کنیم. می‌توانید هر پرسشی را رد کنید یا برای توقف /cancel را بفرستید.",
        ),
    );
    if let Some(replies) = maybe_start_children(pool, link, &reg, "edit", &queue).await? {
        let mut out = vec![intro];
        out.extend(replies);
        return Ok(out);
    }
    if let Some(first) = queue.first().cloned() {
        repo::set_state(pool, link.chat_id, &json!({"flow": "edit", "queue": queue, "current": first, "multi": []})).await.map_err(err)?;
        let mut out = vec![intro];
        out.push(ask_field(link.chat_id, link.locale, reg.get(&first).ok_or("field missing")?, &[]));
        return Ok(out);
    }
    // A registration finished through `/edit` must end in the same completion pipeline as the wizard.
    if p.status == "draft" && super::registration::collecting(pool, link.chat_id).await.map_err(err)? {
        return super::registration::complete(pool, link, vec![]).await;
    }
    // everything required is filled: offer to change anything
    let buttons: Vec<InlineButton> = reg.defs().filter(|d| editable(d)).take(30).map(|d| button(d.label_for(link.locale).to_string(), format!("edit:f:{}", d.key))).collect();
    Ok(vec![Reply::with_keyboard(
        link.chat_id,
        link.locale.pick("Your profile is complete. What would you like to change?", "پروفایل شما کامل است. چه چیزی را می‌خواهید تغییر دهید؟"),
        rows(buttons, 2),
    )])
}

pub(super) fn ask_field(chat_id: i64, loc: Locale, def: &FieldDef, selected: &[String]) -> Reply {
    let mut text = format!("<b>{}</b>\n", render::esc(def.label_for(loc)));
    if def.sensitive {
        text.push_str(loc.pick(
            "This is sensitive information and Telegram will carry it. Skip it if you prefer to tell your matchmaker in person.\n",
            "این اطلاعات حساس است و از طریق تلگرام منتقل می‌شود. اگر ترجیح می‌دهید حضوری به مشاورتان بگویید، آن را رد کنید.\n",
        ));
    }
    let skip = button(loc.pick("Skip", "رد کردن"), "edit:skip");
    match &def.kind {
        FieldKind::Choice(opts) => {
            text.push_str(loc.pick("Choose one:", "یکی را انتخاب کنید:"));
            let mut kb = rows(opts.iter().enumerate().map(|(i, o)| button(pretty(o), format!("edit:c:{i}"))).collect(), 2);
            kb.push(vec![skip]);
            Reply::with_keyboard(chat_id, text, kb)
        }
        FieldKind::MultiChoice(opts) => {
            text.push_str(loc.pick("Choose all that apply, then tap Done:", "همه موارد مناسب را انتخاب کنید، سپس «انجام شد» را بزنید:"));
            let mut kb = rows(
                opts.iter()
                    .enumerate()
                    .map(|(i, o)| button(format!("{}{}", if selected.contains(o) { "✓ " } else { "" }, pretty(o)), format!("edit:m:{i}")))
                    .collect(),
                2,
            );
            kb.push(vec![button(loc.pick("Done", "انجام شد"), "edit:done"), skip]);
            Reply::with_keyboard(chat_id, text, kb)
        }
        FieldKind::Bool => {
            text.push_str(loc.pick("Yes or no?", "بله یا خیر؟"));
            Reply::with_keyboard(chat_id, text, vec![vec![button(loc.pick("Yes", "بله"), "edit:b:1"), button(loc.pick("No", "خیر"), "edit:b:0")], vec![skip]])
        }
        FieldKind::Number => {
            text.push_str(loc.pick("Send a number.", "یک عدد بفرستید."));
            Reply::with_keyboard(chat_id, text, vec![vec![skip]])
        }
        _ => {
            text.push_str(loc.pick("Type your answer.", "پاسخ خود را بنویسید."));
            let mut kb = vec![];
            if has_not_applicable(&def.key) {
                kb.push(vec![button(not_applicable_phrase(loc), "edit:na")]);
            }
            kb.push(vec![skip]);
            Reply::with_keyboard(chat_id, text, kb)
        }
    }
}

/// Free-text fields where "None / not applicable" is a real, storable answer.
const NOT_APPLICABLE_FIELDS: &[&str] = &[
    "health_notes", "lifestyle_notes", "birthplace", "province", "family_origin", "financial_situation",
    "religion", "occupation", "father_occupation", "mother_occupation",
];

fn has_not_applicable(key: &str) -> bool {
    NOT_APPLICABLE_FIELDS.contains(&key)
}

fn not_applicable_phrase(loc: Locale) -> &'static str {
    loc.pick("None / not applicable", "هیچ‌کدام / نامرتبط")
}

pub(super) fn parse_typed(def: &FieldDef, text: &str) -> Option<Value> {
    let t = text.trim();
    match &def.kind {
        FieldKind::Number => parse_number(t).map(Value::Num),
        FieldKind::Text => (t.chars().count() <= 500).then(|| Value::Text(t.to_string())),
        FieldKind::Bool => parse_bool_word(t).map(Value::Bool),
        FieldKind::Choice(opts) => opts.iter().find(|o| pretty(o).eq_ignore_ascii_case(t) || o.eq_ignore_ascii_case(t)).map(|o| Value::Text(o.clone())),
        FieldKind::MultiChoice(opts) => {
            let picked: Option<Vec<String>> = t
                .split([',', '،'])
                .map(|p| p.trim())
                .filter(|p| !p.is_empty())
                .map(|p| opts.iter().find(|o| pretty(o).eq_ignore_ascii_case(p) || o.eq_ignore_ascii_case(p)).cloned())
                .collect();
            picked.filter(|v| !v.is_empty()).map(Value::List)
        }
        FieldKind::Records(_) => None,
    }
}

pub(super) fn state_str(st: &Json, key: &str) -> Option<String> {
    st.get(key).and_then(|v| v.as_str()).map(|s| s.to_string())
}

pub(super) fn state_list(st: &Json, key: &str) -> Vec<String> {
    st.get(key).and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

/// Who supplied an edit: the candidate while their registration is collecting, otherwise the matchmaker.
async fn edit_actor(pool: &SqlitePool, chat_id: i64) -> Result<matchmaking_core::autonomy::Actor, String> {
    if super::registration::collecting(pool, chat_id).await.map_err(err)? {
        Ok(matchmaking_core::autonomy::Actor::Candidate)
    } else {
        Ok(matchmaking_core::autonomy::Actor::Matchmaker)
    }
}

/// The same, recording who supplied the value: the matchmaker in the app, or the candidate in the bot.
pub(super) async fn save_answer_as(
    pool: &SqlitePool,
    link: &Link,
    reg: &FieldRegistry,
    key: &str,
    value: Value,
    actor: matchmaking_core::autonomy::Actor,
) -> Result<Result<String, String>, String> {
    if let Err(e) = reg.validate_value_for(key, &value, link.locale) {
        return Ok(Err(e));
    }
    let mut p = load_profile(pool, &link.profile_id).await?;
    if !p.profile.set(key, value, Provenance::User) {
        return Ok(Ok(link
            .locale
            .pick(
                "Your matchmaker has already filled this in, so only they can change it. I kept it as it is.",
                "مشاورتان قبلاً این را پر کرده است، پس فقط او می‌تواند آن را تغییر دهد. آن را همان‌طور نگه داشتم.",
            )
            .to_string()));
    }
    MmRepository::update_profile_data(pool, &p.profile).await.map_err(err)?;
    MmRepository::audit_as(pool, actor, "update", "profile", &link.profile_id, Some(key)).await;
    Ok(Ok(link.locale.pick("Saved.", "ذخیره شد.").to_string()))
}

/// Move to the next question, or finish.
async fn advance_edit(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, st: &Json, out: Vec<Reply>) -> R {
    let mut queue = state_list(st, "queue");
    if !queue.is_empty() {
        queue.remove(0);
    }
    continue_edit_queue(pool, link, reg, queue, out).await
}

async fn continue_edit_queue(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, queue: Vec<String>, mut out: Vec<Reply>) -> R {
    if let Some(replies) = maybe_start_children(pool, link, reg, "edit", &queue).await? {
        out.extend(replies);
        return Ok(out);
    }
    if let Some(next) = queue.first().cloned() {
        repo::set_state(pool, link.chat_id, &json!({"flow": "edit", "queue": queue, "current": next, "multi": []})).await.map_err(err)?;
        out.push(ask_field(link.chat_id, link.locale, reg.get(&next).ok_or("field missing")?, &[]));
        return Ok(out);
    }
    let p = load_profile(pool, &link.profile_id).await?;
    // A registration finished through `/edit` must end in the same completion pipeline as the wizard.
    if p.status == "draft" && super::registration::collecting(pool, link.chat_id).await.map_err(err)? {
        return super::registration::complete(pool, link, out).await;
    }
    repo::clear_state(pool, link.chat_id).await.map_err(err)?;
    let loc = link.locale;
    let ctx = completion_ctx(pool, &link.profile_id).await?;
    let report = p.profile.completion_report(reg, &ctx);
    out.push(Reply::text(
        link.chat_id,
        match report.completeness {
            Some(c) if c < 1.0 => {
                let percent = num(loc, (c * 100.0).round());
                match loc {
                    Locale::En => format!("Thank you. Your profile is {percent}% complete; send /edit when you are ready to add the rest."),
                    Locale::Fa => format!("ممنون. پروفایل شما {percent}٪ کامل است؛ هر وقت آماده بودید برای افزودن بقیه /edit را بفرستید."),
                }
            }
            _ => loc.pick("Thank you. Your profile is complete.", "ممنون. پروفایل شما کامل است.").to_string(),
        },
    ));
    Ok(out)
}

async fn flow_text(pool: &SqlitePool, link: &Link, st: Json, text: &str) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    if st.get("child").is_some() {
        return child_text(pool, link, st, text).await;
    }
    match state_str(&st, "flow").as_deref() {
        Some("request_info") => requested_answer(pool, link, st, text).await,
        Some("register") => super::registration::text(pool, link, st, text).await,
        Some("edit") => {
            let reg = MmRepository::registry(pool).await.map_err(err)?;
            let Some(key) = state_str(&st, "current") else { return Ok(vec![]) };
            let def = reg.get(&key).ok_or("field missing")?.clone();
            let Some(value) = parse_typed(&def, text) else {
                return Ok(vec![Reply::text(chat_id, loc.pick("I could not read that.", "نتوانستم این را بخوانم.")), ask_field(chat_id, loc, &def, &state_list(&st, "multi"))]);
            };
            let actor = edit_actor(pool, chat_id).await?;
            match save_answer_as(pool, link, &reg, &key, value, actor).await? {
                Err(msg) => Ok(vec![Reply::text(chat_id, format!("{} {}", loc.pick("That does not look right:", "این درست به نظر نمی‌رسد:"), render::esc(&msg))), ask_field(chat_id, loc, &def, &[])]),
                Ok(msg) => advance_edit(pool, link, &reg, &st, vec![Reply::text(chat_id, msg)]).await,
            }
        }
        Some("pref") => pref_text(pool, link, st, text).await,
        Some("reply") => {
            let match_id = state_str(&st, "match_id");
            repo::add_message(pool, &link.profile_id, "in", text, match_id.as_deref()).await.map_err(err)?;
            repo::clear_state(pool, chat_id).await.map_err(err)?;
            Ok(vec![Reply::text(chat_id, loc.pick("Thank you, I have passed that to your matchmaker.", "ممنون، این را به مشاورتان رساندم."))])
        }
        _ => {
            repo::clear_state(pool, chat_id).await.map_err(err)?;
            repo::add_message(pool, &link.profile_id, "in", text, None).await.map_err(err)?;
            Ok(vec![Reply::text(chat_id, loc.pick("Thank you. I have passed your message to your matchmaker.", "ممنون. پیام شما را به مشاورتان رساندم."))])
        }
    }
}

async fn requested_answer(pool: &SqlitePool, link: &Link, state: Json, text: &str) -> R {
    let loc = link.locale;
    let outbox_id = state["outbox_id"].as_i64().ok_or("Request missing")?;
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM mm_outbox WHERE id=? AND profile_id=? AND kind='request_info'")
        .bind(outbox_id).bind(&link.profile_id).fetch_optional(pool).await.map_err(err)?;
    if status.as_deref() == Some("pending") {
        return Ok(vec![Reply::text(link.chat_id, loc.pick("Please wait for the question, or use /cancel.", "لطفاً منتظر پرسش بمانید، یا از /cancel استفاده کنید."))]);
    }
    if status.as_deref() != Some("sent") || state["profile_id"] != link.profile_id || state["linked_at"] != link.linked_at {
        super::agent_message::clear_info(pool, outbox_id).await?;
        repo::add_message(pool, &link.profile_id, "in", text, None).await.map_err(err)?;
        return Ok(vec![Reply::text(link.chat_id, loc.pick("That question is no longer active. Your message was passed to your matchmaker.", "این پرسش دیگر فعال نیست. پیام شما به مشاورتان فرستاده شد."))]);
    }
    let key = state["field"].as_str().ok_or("Request field missing")?;
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let mut transaction = pool.begin().await.map_err(err)?;
    let claimed = sqlx::query("DELETE FROM mm_telegram_state WHERE chat_id=? AND state=?")
        .bind(link.chat_id).bind(state.to_string()).execute(&mut *transaction).await.map_err(err)?;
    if claimed.rows_affected() != 1 { return Ok(vec![]) }
    let linked: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_telegram_links WHERE chat_id=? AND profile_id=? AND linked_at=? AND consent_version=? AND consented_at IS NOT NULL")
        .bind(link.chat_id).bind(&link.profile_id).bind(&link.linked_at).bind(repo::CONSENT_VERSION).fetch_one(&mut *transaction).await.map_err(err)?;
    if linked != 1 {
        transaction.commit().await.map_err(err)?;
        return Ok(vec![]);
    }
    let definition = match super::agent_message::info_field_on(&mut transaction, &link.profile_id, key).await {
        Ok(definition) => definition,
        Err(_) => {
            repo::add_message(&mut *transaction, &link.profile_id, "in", text, None).await.map_err(err)?;
            transaction.commit().await.map_err(err)?;
            return Ok(vec![Reply::text(link.chat_id, loc.pick("That question is no longer needed. Your message was passed to your matchmaker.", "این پرسش دیگر لازم نیست. پیام شما به مشاورتان فرستاده شد."))]);
        }
    };
    let Some(value) = parse_typed(&definition, text).filter(|value| reg.validate_value_for(key, value, loc).is_ok()) else {
        transaction.rollback().await.map_err(err)?;
        return Ok(vec![Reply::text(link.chat_id, loc.pick("I could not read that answer. Please try again, or use /cancel.", "نتوانستم پاسخ را بخوانم. دوباره تلاش کنید، یا از /cancel استفاده کنید."))]);
    };
    let payload = serde_json::to_value(value).map_err(err)?;
    let run_id = crate::ai::repo::insert_run(&mut *transaction, Some(&link.profile_id), None, "extract", "rules", "telegram", false, "", None, &json!({"ambiguous":[],"request_outbox_id":outbox_id})).await.map_err(err)?;
    crate::ai::repo::insert_suggestion(&mut *transaction, &link.profile_id, run_id, "field", key, &payload, text, 1.0, false, "telegram", "rule").await.map_err(err)?;
    repo::add_message(&mut *transaction, &link.profile_id, "in", text, None).await.map_err(err)?;
    sqlx::query("INSERT INTO mm_audit_log(org_id,actor,action,entity,entity_id,detail,at) VALUES (?,'system','request_info_answer','profile',?,NULL,?)")
        .bind(crate::mm::repository::ORG).bind(&link.profile_id).bind(chrono::Utc::now().to_rfc3339()).execute(&mut *transaction).await.map_err(err)?;
    transaction.commit().await.map_err(err)?;
    crate::mm::autonomy::settle_extraction(pool, &link.profile_id, run_id, &std::collections::BTreeSet::new()).await?;
    Ok(vec![Reply::text(link.chat_id, loc.pick("Thank you. Your answer was received for your profile.", "ممنون. پاسخ شما برای پروفایلتان دریافت شد."))])
}

// ------------------------------------------------------------------ preferences

fn pref_fields(reg: &FieldRegistry) -> Vec<&FieldDef> {
    reg.defs().filter(|d| matches!(d.kind, FieldKind::Number | FieldKind::Bool | FieldKind::Choice(_) | FieldKind::MultiChoice(_))).take(30).collect()
}

async fn show_preferences(pool: &SqlitePool, link: &Link) -> R {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let prefs = MmRepository::get_preferences(pool, &link.profile_id).await.map_err(err)?;
    let loc = link.locale;
    let mut text = format!("<b>{}</b>\n", loc.pick("What you are looking for", "آنچه به دنبالش هستید"));
    if prefs.is_empty() {
        text.push_str(loc.pick("Nothing set yet.\n", "هنوز چیزی تنظیم نشده است.\n"));
    }
    let mut kb: Keyboard = vec![];
    for (i, p) in prefs.iter().enumerate() {
        text.push_str(&format!("{}. {}\n", num(loc, i + 1), render::user_text(loc, &describe_preference_for(p, &reg, loc))));
        kb.push(vec![button(format!("{} {}", loc.pick("Remove", "حذف"), num(loc, i + 1)), format!("pref:del:{}", p.id))]);
    }
    kb.push(vec![button(loc.pick("Add something", "افزودن مورد"), "pref:add")]);
    Ok(vec![Reply::with_keyboard(link.chat_id, text, kb)])
}

fn strength_keyboard(loc: Locale) -> Keyboard {
    vec![
        vec![button(loc.pick("Must have", "حتماً باشد"), "pref:s:required"), button(loc.pick("Deal-breaker", "غیرقابل‌قبول"), "pref:s:deal_breaker")],
        vec![button(loc.pick("Preferred", "ترجیحاً"), "pref:s:preferred"), button(loc.pick("Nice to have", "خوب است باشد"), "pref:s:flexible")],
    ]
}

async fn finish_preference(pool: &SqlitePool, link: &Link, st: &Json, strength: Strength) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let field = state_str(st, "field").ok_or("state lost")?;
    let def = reg.get(&field).ok_or("field missing")?;
    let cond = match &def.kind {
        FieldKind::Choice(_) | FieldKind::MultiChoice(_) => Condition { field: field.clone(), op: ConditionOp::In, value: Some(Value::List(state_list(st, "values"))), value2: None, value_rel: None, value2_rel: None },
        FieldKind::Bool => Condition { field: field.clone(), op: ConditionOp::Eq, value: Some(Value::Bool(st.get("bool").and_then(|v| v.as_bool()).unwrap_or(true))), value2: None, value_rel: None, value2_rel: None },
        _ => {
            let lo = st.get("lo").and_then(|v| v.as_f64());
            let hi = st.get("hi").and_then(|v| v.as_f64());
            let (op, value, value2) = match (lo, hi) {
                (Some(l), Some(h)) => (ConditionOp::Between, Some(Value::Num(l)), Some(Value::Num(h))),
                (Some(l), None) => (ConditionOp::Ge, Some(Value::Num(l)), None),
                (None, Some(h)) => (ConditionOp::Le, Some(Value::Num(h)), None),
                (None, None) => {
                    repo::clear_state(pool, chat_id).await.map_err(err)?;
                    return Ok(vec![Reply::text(chat_id, loc.pick("Nothing was set, so I did not add anything.", "چیزی تنظیم نشد، پس چیزی اضافه نکردم."))]);
                }
            };
            Condition { field: field.clone(), op, value, value2, value_rel: None, value2_rel: None }
        }
    };
    let pref = Preference { id: uuid::Uuid::new_v4().to_string(), condition: cond, strength, importance: 3, note: None };
    if let Err(e) = validate_preference_for(&pref, &reg, loc) {
        repo::clear_state(pool, chat_id).await.map_err(err)?;
        return Ok(vec![Reply::text(chat_id, format!("{} {}", loc.pick("I could not add that:", "نتوانستم این را اضافه کنم:"), render::esc(&e)))]);
    }
    let mut prefs = MmRepository::get_preferences(pool, &link.profile_id).await.map_err(err)?;
    if prefs.len() >= MAX_PREFERENCES {
        repo::clear_state(pool, chat_id).await.map_err(err)?;
        return Ok(vec![Reply::text(chat_id, loc.pick("You already have the maximum number of preferences.", "شما به حداکثر تعداد ترجیح‌ها رسیده‌اید."))]);
    }
    let described = describe_preference_for(&pref, &reg, loc);
    prefs.push(pref);
    MmRepository::save_preferences(pool, &link.profile_id, &prefs).await.map_err(err)?;
    MmRepository::audit(pool, "update_preferences", "profile", &link.profile_id, Some(&format!("{} items", prefs.len()))).await;
    repo::clear_state(pool, chat_id).await.map_err(err)?;
    Ok(vec![Reply::text(chat_id, format!("{} {}\n{}", loc.pick("Added:", "اضافه شد:"), render::user_text(loc, &described), loc.pick("Send /preferences to review.", "برای مرور /preferences را بفرستید.")))])
}

async fn pref_text(pool: &SqlitePool, link: &Link, mut st: Json, text: &str) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    let step = state_str(&st, "step").unwrap_or_default();
    if step != "lo" && step != "hi" {
        return Ok(vec![Reply::text(chat_id, loc.pick("Please use the buttons, or send /cancel.", "لطفاً از دکمه‌ها استفاده کنید یا /cancel را بفرستید."))]);
    }
    let t = text.trim();
    let value = if is_skip_word(t) { Some(Json::Null) } else { parse_number(t).filter(|n| n.is_finite()).map(|n| json!(n)) };
    let Some(value) = value else {
        return Ok(vec![Reply::text(chat_id, loc.pick("Please send a number, or the word skip.", "لطفاً یک عدد بفرستید یا بنویسید «رد»."))]);
    };
    st[&step] = value;
    if step == "lo" {
        st["step"] = json!("hi");
        repo::set_state(pool, chat_id, &st).await.map_err(err)?;
        return Ok(vec![Reply::text(chat_id, loc.pick("And the highest? Send a number, or the word skip.", "و بیشترین مقدار؟ یک عدد بفرستید یا بنویسید «رد»."))]);
    }
    st["step"] = json!("strength");
    repo::set_state(pool, chat_id, &st).await.map_err(err)?;
    Ok(vec![Reply::with_keyboard(chat_id, loc.pick("How important is this?", "این چقدر مهم است؟"), strength_keyboard(loc))])
}

// ------------------------------------------------------------------ buttons

/// Flows redraw the buttons of the message that was tapped; they cannot know its id, so it is filled in here.
fn with_message_id(replies: Vec<Reply>, chat_id: i64, message_id: Option<i64>) -> Vec<Reply> {
    replies
        .into_iter()
        .filter_map(|r| match r {
            Reply::EditMarkup { message_id: 0, keyboard, .. } => message_id.map(|mid| Reply::EditMarkup { chat_id, message_id: mid, keyboard }),
            other => Some(other),
        })
        .collect()
}

fn toast(id: &str, text: &str) -> Reply {
    Reply::AnswerCallback { id: id.to_string(), text: Some(text.to_string()) }
}

fn done(id: &str) -> Reply {
    Reply::AnswerCallback { id: id.to_string(), text: None }
}

async fn handle_callback(pool: &SqlitePool, cb: CallbackQuery) -> R {
    let (chat_id, message_id) = match &cb.message {
        Some(m) => (m.chat.id, Some(m.message_id)),
        None => (cb.from.id, None),
    };
    if cb.message.as_ref().map_or(false, |m| m.chat.kind != "private") || cb.from.is_bot || cb.from.id != chat_id {
        return Ok(vec![done(&cb.id)]);
    }
    let Some(link) = repo::link_by_chat(pool, chat_id).await.map_err(err)? else {
        let guessed = Locale::parse_or_default(cb.from.language_code.as_deref().unwrap_or(""));
        return Ok(vec![toast(&cb.id, guessed.pick("This chat is not linked to a profile.", "این گفتگو به هیچ پروفایلی وصل نیست."))]);
    };
    let loc = link.locale;
    let invalid = loc.pick("This button is no longer valid.", "این دکمه دیگر معتبر نیست.");
    let unavailable = loc.pick("This introduction is no longer available.", "این معرفی دیگر در دسترس نیست.");
    let data = cb.data.clone().unwrap_or_default();
    let (verb, rest) = data.split_once(':').unwrap_or((data.as_str(), ""));
    let clear = |kb: Option<Keyboard>| message_id.map(|mid| Reply::EditMarkup { chat_id, message_id: mid, keyboard: kb });
    let mut out: Vec<Reply> = vec![];

    // Self-service registration buttons are pressed before consent exists, so they run before the consent gate.
    if verb == "reg" {
        return super::registration::callback(pool, &link, &cb.id, rest).await;
    }

    if verb == "lang" {
        let Some(chosen) = Locale::parse(rest) else { return Ok(vec![toast(&cb.id, invalid)]) };
        repo::set_language(pool, &link.profile_id, chosen).await.map_err(err)?;
        out.push(done(&cb.id));
        out.extend(clear(None));
        out.push(Reply::text(chat_id, render::language_changed_text(chosen)));
        if !link.consented {
            out.push(consent_prompt(chat_id, chosen));
        }
        return Ok(out);
    }

    if verb == "consent" {
        if link.consented {
            return Ok(vec![toast(&cb.id, loc.pick("Already answered.", "قبلاً پاسخ داده شده است."))]);
        }
        out.push(done(&cb.id));
        out.extend(clear(None));
        if rest == "y" {
            repo::set_consent(pool, &link.profile_id).await.map_err(err)?;
            MmRepository::audit(pool, "telegram_consent", "profile", &link.profile_id, Some(&format!("v{}", repo::CONSENT_VERSION))).await;
            let p = load_profile(pool, &link.profile_id).await?;
            out.push(Reply::text(chat_id, render::welcome_text(loc, &greeting_name(&p.profile, loc))));
        } else {
            repo::delete_link(pool, &link.profile_id).await.map_err(err)?;
            out.push(Reply::text(chat_id, render::consent_declined_text(loc)));
        }
        return Ok(out);
    }
    if !link.consented {
        return Ok(vec![toast(&cb.id, loc.pick("Please answer the privacy notice first.", "لطفاً ابتدا به اعلان حریم خصوصی پاسخ دهید."))]);
    }

    match verb {
        "intro" => {
            let Some((answer, match_id)) = rest.split_once(':') else { return Ok(vec![toast(&cb.id, invalid)]) };
            let Some(m) = MatchRepo::get(pool, match_id).await.map_err(err)? else { return Ok(vec![toast(&cb.id, unavailable)]) };
            if m.profile_a != link.profile_id && m.profile_b != link.profile_id {
                // Someone pressed a button for a match that is not theirs: refuse without saying anything about it.
                return Ok(vec![toast(&cb.id, invalid)]);
            }
            let (side, mine, other) = my_side(&m, &link.profile_id);
            if !matchmaking_core::can_record_responses(m.status) {
                out.push(toast(&cb.id, loc.pick("This introduction is no longer open.", "این معرفی دیگر باز نیست.")));
                out.extend(clear(None));
                return Ok(out);
            }
            let response = match answer {
                "y" => Interest::Interested,
                "n" => Interest::NotInterested,
                _ => return Ok(vec![toast(&cb.id, invalid)]),
            };
            if mine == response {
                return Ok(vec![toast(&cb.id, loc.pick("Already recorded.", "قبلاً ثبت شده است."))]);
            }
            let (_, mut new_status) = set_response_inner(pool, &m.id, side, response, loc).await?;
            // Agent introductions complete the mutual-interest workflow only after real
            // Telegram buttons from both participants. No contact values are sent.
            if new_status == MatchStatus::BothInterested {
                let agent_introduction: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_match_events WHERE match_id=? AND to_status='introduction_proposed' AND actor LIKE 'agent:%'")
                    .bind(&m.id).fetch_one(pool).await.map_err(err)?;
                if agent_introduction > 0 {
                    crate::mm::match_commands::transition_match_as(pool, matchmaking_core::autonomy::Actor::System,
                        &m.id, MatchStatus::ContactExchanged, None, None, None, loc).await?;
                    new_status = MatchStatus::ContactExchanged;
                }
            }
            out.push(done(&cb.id));
            out.extend(clear(None));
            match (response, new_status) {
                // both-interested and declined notices come from the notification layer, to avoid saying things twice
                (Interest::Interested, MatchStatus::BothInterested | MatchStatus::ContactExchanged) => {}
                (Interest::NotInterested, _) => out.push(Reply::text(chat_id, loc.pick("Understood, thank you. I have noted that you are not interested. Nothing more will be shared.", "متوجه شدم، ممنون. ثبت کردم که علاقه‌ای ندارید. چیز دیگری به اشتراک گذاشته نمی‌شود."))),
                (Interest::Interested, _) => {
                    let name = other_name(pool, &other, link.locale).await?;
                    out.push(Reply::text(chat_id, match loc {
                        Locale::En => format!("Thank you! I will let you know when {} has answered.", render::esc(&name)),
                        Locale::Fa => format!("ممنون! وقتی {} پاسخ داد به شما خبر می‌دهم.", render::user_text(loc, &name)),
                    }));
                }
                _ => {}
            }
            Ok(out)
        }
        "match" => {
            let Some(match_id) = rest.strip_prefix("open:") else { return Ok(vec![toast(&cb.id, invalid)]) };
            let ms = visible_matches(pool, &link.profile_id).await?;
            match ms.iter().find(|m| m.id == match_id) {
                Some(m) => {
                    out.push(done(&cb.id));
                    out.extend(open_match(pool, &link, m).await?);
                    Ok(out)
                }
                None => Ok(vec![toast(&cb.id, unavailable)]),
            }
        }
        "set" => match rest {
            "n:on" | "n:off" => {
                repo::set_notifications(pool, &link.profile_id, rest == "n:on").await.map_err(err)?;
                out.push(toast(&cb.id, if rest == "n:on" { loc.pick("Notifications on", "اعلان‌ها روشن شد") } else { loc.pick("Notifications off", "اعلان‌ها خاموش شد") }));
                let refreshed = Link { notifications_enabled: rest == "n:on", ..link.clone() };
                out.extend(clear(None));
                out.extend(show_settings(&refreshed)?);
                Ok(out)
            }
            "lang" => Ok(vec![done(&cb.id), Reply::with_keyboard(chat_id, render::language_prompt_text(), language_keyboard())]),
            "unlink" => Ok(vec![done(&cb.id), Reply::with_keyboard(chat_id, loc.pick("Unlink this chat from your profile?", "این گفتگو از پروفایل شما جدا شود؟"), vec![vec![button(loc.pick("Yes, unlink", "بله، جدا شود"), "unlink:y"), button(loc.pick("Keep", "نگه داشتن"), "unlink:n")]])]),
            "forget" => Ok(vec![done(&cb.id), Reply::with_keyboard(chat_id, loc.pick("Ask your matchmaker to delete all your data?", "از مچ‌میکر بخواهید همه داده‌های شما را حذف کند؟"), vec![vec![button(loc.pick("Yes, delete my data", "بله، داده‌هایم حذف شود"), "forget:y"), button(loc.pick("Keep", "نگه داشتن"), "forget:n")]])]),
            _ => Ok(vec![toast(&cb.id, invalid)]),
        },
        "unlink" => {
            out.push(done(&cb.id));
            out.extend(clear(None));
            if rest == "y" {
                repo::delete_link(pool, &link.profile_id).await.map_err(err)?;
                MmRepository::audit(pool, "telegram_unlink", "profile", &link.profile_id, None).await;
                out.push(Reply::text(chat_id, loc.pick("Done. This chat is no longer linked. Your matchmaker can send a new invitation if you want to reconnect.", "انجام شد. این گفتگو دیگر وصل نیست. اگر خواستید دوباره وصل شوید، مچ‌میکر می‌تواند دعوت‌نامه جدیدی بفرستد.")));
            } else {
                out.push(Reply::text(chat_id, loc.pick("Okay, nothing changed.", "باشه، چیزی تغییر نکرد.")));
            }
            Ok(out)
        }
        "forget" => {
            out.push(done(&cb.id));
            out.extend(clear(None));
            if rest == "y" {
                let created = repo::add_request(pool, &link.profile_id, "deletion").await.map_err(err)?;
                if created {
                    MmRepository::audit(pool, "data_deletion_requested", "profile", &link.profile_id, None).await;
                }
                out.push(Reply::text(chat_id, loc.pick("I have asked your matchmaker to delete your data. They will confirm once it is done.", "از مچ‌میکر خواستم داده‌های شما را حذف کند. پس از انجام، تأیید خواهد کرد.")));
            } else {
                out.push(Reply::text(chat_id, loc.pick("Okay, nothing changed.", "باشه، چیزی تغییر نکرد.")));
            }
            Ok(out)
        }
        "q" => questionnaire_callback(pool, &link, &cb.id, rest, message_id).await,
        "edit" => Ok(with_message_id(edit_callback(pool, &link, &cb.id, rest, out).await?, chat_id, message_id)),
        "pref" => Ok(with_message_id(pref_callback(pool, &link, &cb.id, rest, out).await?, chat_id, message_id)),
        _ => Ok(vec![toast(&cb.id, invalid)]),
    }
}

async fn edit_callback(pool: &SqlitePool, link: &Link, cb_id: &str, rest: &str, mut out: Vec<Reply>) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    let invalid = loc.pick("This button is no longer valid.", "این دکمه دیگر معتبر نیست.");
    let closed = loc.pick("This question is no longer open.", "این پرسش دیگر باز نیست.");
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    out.push(done(cb_id));

    // "edit:f:<key>" starts a single-field edit from the menu
    if let Some(key) = rest.strip_prefix("f:") {
        let Some(def) = reg.get(key).filter(|d| editable(d)) else { return Ok(vec![toast(cb_id, invalid)]) };
        if matches!(def.kind, FieldKind::Records(_)) {
            let mut out = vec![done(cb_id)];
            out.extend(start_child_editor(pool, link, &reg, "edit", vec![key.to_string()]).await?);
            return Ok(out);
        }
        repo::set_state(pool, chat_id, &json!({"flow": "edit", "queue": [key], "current": key, "multi": []})).await.map_err(err)?;
        out.push(ask_field(chat_id, loc, def, &[]));
        return Ok(out);
    }
    // The same button handling serves the profile editor and the self-service registration wizard.
    let Some(st) = repo::get_state(pool, chat_id).await.map_err(err)?.filter(|s| matches!(state_str(s, "flow").as_deref(), Some("edit") | Some("register"))) else {
        return Ok(vec![toast(cb_id, loc.pick("This question is no longer open. Send /edit to start again.", "این پرسش دیگر باز نیست. برای شروع دوباره /edit را بفرستید."))]);
    };
    let registering = state_str(&st, "flow").as_deref() == Some("register");
    if st.get("child").is_some() {
        return child_callback(pool, link, cb_id, rest, st, out).await;
    }
    let Some(key) = state_str(&st, "current") else { return Ok(vec![toast(cb_id, closed)]) };
    let def = reg.get(&key).ok_or("field missing")?.clone();

    if rest == "skip" {
        return if registering {
            super::registration::advance(pool, link, &reg, &st, out).await
        } else {
            advance_edit(pool, link, &reg, &st, out).await
        };
    }
    let value: Option<Value> = match (rest.split_once(':'), &def.kind) {
        (Some(("c", i)), FieldKind::Choice(opts)) => i.parse::<usize>().ok().and_then(|i| opts.get(i)).map(|o| Value::Text(o.clone())),
        (Some(("b", v)), FieldKind::Bool) => Some(Value::Bool(v == "1")),
        (Some(("m", i)), FieldKind::MultiChoice(opts)) => {
            // toggle one option and redraw the buttons
            let Some(opt) = i.parse::<usize>().ok().and_then(|i| opts.get(i)).cloned() else { return Ok(vec![toast(cb_id, invalid)]) };
            let mut sel = state_list(&st, "multi");
            if let Some(pos) = sel.iter().position(|s| *s == opt) { sel.remove(pos); } else { sel.push(opt); }
            let mut st2 = st.clone();
            st2["multi"] = json!(sel);
            repo::set_state(pool, chat_id, &st2).await.map_err(err)?;
            out.pop();
            out.push(done(cb_id));
            if let Reply::Send { keyboard, .. } = ask_field(chat_id, loc, &def, &sel) {
                out.push(Reply::EditMarkup { chat_id, message_id: 0, keyboard }); // caller fills in the message id
            }
            return Ok(out);
        }
        _ if rest == "done" && matches!(def.kind, FieldKind::MultiChoice(_)) => {
            let sel = state_list(&st, "multi");
            if sel.is_empty() { None } else { Some(Value::List(sel)) }
        }
        _ if rest == "na" && matches!(def.kind, FieldKind::Text) && has_not_applicable(&key) => {
            Some(Value::Text(not_applicable_phrase(loc).to_string()))
        }
        _ => None,
    };
    let Some(value) = value else { return Ok(vec![toast(cb_id, loc.pick("Please choose at least one option, or Skip.", "لطفاً دست‌کم یک گزینه انتخاب کنید یا رد کنید."))]) };
    let actor = edit_actor(pool, chat_id).await?;
    match save_answer_as(pool, link, &reg, &key, value, actor).await? {
        Err(msg) => {
            out.push(Reply::text(chat_id, format!("{} {}", loc.pick("That does not look right:", "این درست به نظر نمی‌رسد:"), render::esc(&msg))));
            Ok(out)
        }
        Ok(msg) => {
            out.push(Reply::text(chat_id, msg));
            if registering {
                super::registration::advance(pool, link, &reg, &st, out).await
            } else {
                advance_edit(pool, link, &reg, &st, out).await
            }
        }
    }
}

async fn pref_callback(pool: &SqlitePool, link: &Link, cb_id: &str, rest: &str, mut out: Vec<Reply>) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    let invalid = loc.pick("This button is no longer valid.", "این دکمه دیگر معتبر نیست.");
    let closed = loc.pick("This question is no longer open.", "این پرسش دیگر باز نیست.");
    let done_label = loc.pick("Done", "تمام");
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    out.push(done(cb_id));

    if rest == "add" {
        let buttons: Vec<InlineButton> = pref_fields(&reg).into_iter().map(|d| button(d.label_for(loc).to_string(), format!("pref:f:{}", d.key))).collect();
        repo::set_state(pool, chat_id, &json!({"flow": "pref", "step": "field"})).await.map_err(err)?;
        out.push(Reply::with_keyboard(chat_id, loc.pick("What is it about?", "درباره چیست؟"), rows(buttons, 2)));
        return Ok(out);
    }
    if let Some(id) = rest.strip_prefix("del:") {
        let mut prefs = MmRepository::get_preferences(pool, &link.profile_id).await.map_err(err)?;
        let before = prefs.len();
        prefs.retain(|p| p.id != id);
        if prefs.len() == before {
            return Ok(vec![toast(cb_id, loc.pick("That was already removed.", "این قبلاً حذف شده است."))]);
        }
        MmRepository::save_preferences(pool, &link.profile_id, &prefs).await.map_err(err)?;
        MmRepository::audit(pool, "update_preferences", "profile", &link.profile_id, Some(&format!("{} items", prefs.len()))).await;
        out.extend(show_preferences(pool, link).await?);
        return Ok(out);
    }
    let Some(mut st) = repo::get_state(pool, chat_id).await.map_err(err)?.filter(|s| state_str(s, "flow").as_deref() == Some("pref")) else {
        return Ok(vec![toast(cb_id, loc.pick("This question is no longer open. Send /preferences to start again.", "این پرسش دیگر باز نیست. برای شروع دوباره /preferences را بفرستید."))]);
    };

    if let Some(key) = rest.strip_prefix("f:") {
        let Some(def) = pref_fields(&reg).into_iter().find(|d| d.key == key).cloned() else { return Ok(vec![toast(cb_id, invalid)]) };
        st = json!({"flow": "pref", "step": "value", "field": key, "values": []});
        match &def.kind {
            FieldKind::Choice(opts) | FieldKind::MultiChoice(opts) => {
                repo::set_state(pool, chat_id, &st).await.map_err(err)?;
                let mut kb = rows(opts.iter().enumerate().map(|(i, o)| button(pretty(o), format!("pref:m:{i}"))).collect(), 2);
                kb.push(vec![button(done_label, "pref:done")]);
                out.push(Reply::with_keyboard(chat_id, format!("<b>{}</b>\n{}", render::esc(def.label_for(loc)), loc.pick("Tap every option you mean, then Done:", "هر گزینه‌ای که منظورتان است را بزنید، سپس «تمام»:")), kb));
            }
            FieldKind::Bool => {
                repo::set_state(pool, chat_id, &st).await.map_err(err)?;
                out.push(Reply::with_keyboard(chat_id, format!("<b>{}</b>", render::esc(def.label_for(loc))), vec![vec![button(loc.pick("Yes", "بله"), "pref:b:1"), button(loc.pick("No", "خیر"), "pref:b:0")]]));
            }
            _ => {
                st["step"] = json!("lo");
                repo::set_state(pool, chat_id, &st).await.map_err(err)?;
                out.push(Reply::text(chat_id, format!("<b>{}</b>\n{}", render::esc(def.label_for(loc)), loc.pick("What is the lowest you would accept? Send a number, or the word skip.", "کمترین مقداری که می‌پذیرید چیست؟ یک عدد بفرستید یا بنویسید «رد».")) ));
            }
        }
        return Ok(out);
    }
    let field = state_str(&st, "field").unwrap_or_default();
    let Some(def) = reg.get(&field).cloned() else { return Ok(vec![toast(cb_id, closed)]) };

    if let Some(i) = rest.strip_prefix("m:") {
        let (FieldKind::Choice(opts) | FieldKind::MultiChoice(opts)) = &def.kind else { return Ok(vec![toast(cb_id, invalid)] ) };
        let Some(opt) = i.parse::<usize>().ok().and_then(|i| opts.get(i)).cloned() else { return Ok(vec![toast(cb_id, invalid)]) };
        let mut vals = state_list(&st, "values");
        if let Some(pos) = vals.iter().position(|s| *s == opt) { vals.remove(pos); } else { vals.push(opt); }
        st["values"] = json!(vals);
        repo::set_state(pool, chat_id, &st).await.map_err(err)?;
        let mut kb = rows(opts.iter().enumerate().map(|(i, o)| button(format!("{}{}", if vals.contains(o) { "✓ " } else { "" }, pretty(o)), format!("pref:m:{i}"))).collect(), 2);
        kb.push(vec![button(done_label, "pref:done")]);
        out.push(Reply::EditMarkup { chat_id, message_id: 0, keyboard: Some(kb) }); // caller fills in the message id
        return Ok(out);
    }
    if rest == "done" {
        if state_list(&st, "values").is_empty() {
            return Ok(vec![toast(cb_id, loc.pick("Choose at least one option first.", "ابتدا دست‌کم یک گزینه انتخاب کنید."))]);
        }
        st["step"] = json!("strength");
        repo::set_state(pool, chat_id, &st).await.map_err(err)?;
        out.push(Reply::with_keyboard(chat_id, loc.pick("How important is this?", "این چقدر مهم است؟"), strength_keyboard(loc)));
        return Ok(out);
    }
    if let Some(v) = rest.strip_prefix("b:") {
        st["bool"] = json!(v == "1");
        st["step"] = json!("strength");
        repo::set_state(pool, chat_id, &st).await.map_err(err)?;
        out.push(Reply::with_keyboard(chat_id, loc.pick("How important is this?", "این چقدر مهم است؟"), strength_keyboard(loc)));
        return Ok(out);
    }
    if let Some(s) = rest.strip_prefix("s:") {
        if state_str(&st, "step").as_deref() != Some("strength") {
            return Ok(vec![toast(cb_id, loc.pick("Please answer the earlier question first.", "لطفاً ابتدا به پرسش قبلی پاسخ دهید."))]);
        }
        let strength = match s {
            "required" => Strength::Required,
            "deal_breaker" => Strength::DealBreaker,
            "preferred" => Strength::Preferred,
            "flexible" => Strength::Flexible,
            _ => return Ok(vec![toast(cb_id, invalid)]),
        };
        out.extend(finish_preference(pool, link, &st, strength).await?);
        return Ok(out);
    }
    Ok(vec![toast(cb_id, invalid)])
}
