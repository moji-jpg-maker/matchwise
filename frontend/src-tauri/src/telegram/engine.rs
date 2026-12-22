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
use super::fields::{has_not_applicable, not_applicable_phrase, option_label, parse_number, rows};
pub(super) use super::fields::{normalize_digits, parse_typed};
use crate::mm::photo_repo::{PhotoRepo, PhotoRow, MAX_PHOTOS_PER_PROFILE, MAX_PHOTO_BYTES};
use crate::questionnaires::{repo as qrepo, service as qservice};
use crate::mm::match_repo::{MatchRepo, MatchRow};
use crate::mm::repository::{MmRepository, StoredProfile};
use matchmaking_core::{
    describe_preference_for, first_name_for, first_name_opt, localize_digits, validate_preference_for, Condition, ConditionOp, FieldDef, FieldKind,
    FieldRegistry, Interest, Locale, MatchStatus, Preference, Profile, Provenance, Strength, TransitionContext, TransitionRequest, Value,
};
use serde_json::{json, Value as Json};
use sqlx::SqlitePool;

type R = Result<Vec<Reply>, String>;

pub(super) const SAVE_ERROR_PREFIX: &str = "candidate save failed: ";

pub(super) const FIELD_SAVE_ERROR_PREFIX: &str = "candidate field save failed: ";

pub(super) fn field_save_error(label: &str, error: impl std::fmt::Display) -> String {
    format!("{FIELD_SAVE_ERROR_PREFIX}{}", json!([label, error.to_string()]))
}

pub(super) fn save_error(error: impl std::fmt::Display) -> String {
    format!("{SAVE_ERROR_PREFIX}{error}")
}

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

const MAX_TEXT_CHARS: usize = 2000;
pub(super) const MAX_PREFERENCES: usize = 100;

pub async fn handle_update(pool: &SqlitePool, update: Update) -> R {
    handle_update_with_store(pool, update, None).await.map_err(|error| error.detail().to_owned())
}

/// The same as [`handle_update`], with the photo store available so a candidate can remove one of their photos
/// (the row and the file). The worker passes its store; tests that do not touch photos can use [`handle_update`].
pub(super) async fn handle_update_with_store(pool: &SqlitePool, update: Update, store: Option<&crate::mm::photo_repo::PhotoStore>) -> Result<Vec<Reply>, super::user_error::UserError> {
    if let Some(cb) = update.callback_query {
        return handle_callback(pool, cb, store).await;
    }
    if let Some(msg) = update.message {
        return Ok(handle_message(pool, msg).await?);
    }
    Ok(vec![])
}

/// "/start abc" -> ("start", "abc"); "/help@MyBot" -> ("help", "").
pub(crate) fn parse_command(text: &str) -> Option<(String, String)> {
    let rest = text.strip_prefix('/')?;
    let (cmd, arg) = match rest.split_once(char::is_whitespace) {
        Some((c, a)) => (c, a.trim()),
        None => (rest, ""),
    };
    let cmd = cmd.split('@').next().unwrap_or("").to_lowercase();
    Some((cmd, arg.to_string()))
}

fn num(loc: Locale, value: impl std::fmt::Display) -> String {
    localize_digits(loc, &value.to_string())
}

pub(super) fn greeting_name(profile: &Profile, loc: Locale) -> String {
    first_name_opt(profile, true).unwrap_or_else(|| loc.pick("there", "دوست عزیز").to_string())
}

fn is_skip_word(text: &str) -> bool {
    let word = text.trim();
    word.eq_ignore_ascii_case("skip") || word == "رد"
}

pub(super) fn language_keyboard() -> Keyboard {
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
    let link = existing.as_ref().filter(|link| link.consented);
    if existing.is_some() && super::registration::is_blocked(pool, chat_id).await.map_err(err)? {
        return Ok(vec![Reply::remove_keyboard(chat_id, loc.pick("This bot is unavailable for this chat.", "این ربات برای این گفتگو در دسترس نیست."))]);
    }
    if let (Some(link), Some(entry)) = (link, msg.text.as_deref().and_then(|text| super::bottom_menu::find(super::bottom_menu::CANDIDATE, text))) {
        let state = repo::get_state(pool, chat_id).await.map_err(err)?;
        if let Some(legacy) = state.as_ref().filter(|state| state["flow"] == "match_chat") {
            super::chat_targets::migrate(pool, link, legacy).await?;
        }
        let switched = super::chat_targets::cancel(pool, chat_id).await?;
        crate::runtime::metrics::inc_telegram_menu_tap("candidate", switched);
        if !super::registration::active(pool, chat_id).await.map_err(err)?
            && !state.is_some_and(|state| state["paused"] == true || state["flow"] == "template_ai") {
            repo::clear_state(pool, chat_id).await.map_err(err)?;
        }
        let mut replies = command(pool, link, entry.command, "").await?;
        super::bottom_menu::remove_back(&mut replies);
        if switched {
            if let Some(Reply::Send { text, .. } | Reply::Menu { text, .. }) = replies.first_mut() {
                text.insert_str(0, loc.pick("You’re now chatting with your matchmaker.\n\n", "اکنون با مشاورتان گفتگو می‌کنید.\n\n"));
            }
        }
        return Ok(replies);
    }
    if msg.contact.is_some() {
        let mut replies = vec![Reply::remove_keyboard(chat_id, loc.pick(
            "Please type your phone number instead of sharing a contact.",
            "لطفاً به‌جای اشتراک مخاطب، شماره تلفن خود را تایپ کنید.",
        ))];
        if existing.is_none() {
            replies.extend(super::registration::onboarding_prompt(pool, chat_id).await?);
        }
        return Ok(replies);
    }
    let mut state = None;
    if let Some(link) = link {
        state = repo::get_state(pool, chat_id).await.map_err(err)?
            .filter(|state| state["flow"] != "onboarding_locale" && state["paused"] != true);
        if let Some(legacy) = state.as_ref().filter(|state| state["flow"] == "match_chat") {
            super::chat_targets::migrate(pool, link, legacy).await?;
            state = None;
        }
        if msg.text.as_deref().and_then(parse_command).is_some_and(|(cmd, _)| cmd == "chats") {
        return super::chat_targets::picker(pool, link, link.locale.pick("Chats", "گفتگوها")).await;
        }
    }
    // Open registration is the only unauthenticated surface: bound how fast one chat can talk, and drop blocked chats.
    let registering = super::registration::active(pool, chat_id).await.map_err(err)?;
    if let Some(link) = link {
        if msg.text.as_deref().and_then(parse_command).is_none() {
            if let Some(id) = super::chat_targets::reply_match(pool, chat_id, &msg).await? {
                return super::match_chat::relay(pool, link, &msg, &id).await;
            }
            if !registering && state.is_none() {
                let is_template = if let Some(text) = msg.text.as_deref().filter(|text| text.lines().count() >= 10) {
                    let registry = MmRepository::registry(pool).await.map_err(err)?;
                    matchmaking_core::candidate_template_match(&registry, text).matched >= 10
                } else {
                    false
                };
                if !is_template {
                    if let Some(replies) = super::chat_targets::route(pool, link, &msg).await? {
                        return Ok(replies);
                    }
                }
            }
        }
    }
    if (existing.is_none() || registering) && super::registration::throttled(pool, chat_id).await.map_err(err)? {
        return Ok(vec![Reply::text(chat_id, render::too_many_messages_text(loc))]);
    }
    if existing.is_none() && super::registration::is_blocked(pool, chat_id).await.map_err(err)? {
        return Ok(vec![]);
    }
    if existing.is_none() {
        if let Some(text) = msg.text.as_deref().filter(|text| parse_command(text).is_none()) {
            if let Some(replies) = super::registration::onboarding_answer(pool, chat_id, from.username.as_deref(), text).await? {
                return Ok(replies);
            }
        }
    }
    ordinary_message(pool, msg, existing, loc, from).await
}

pub(super) async fn matchmaker_message(pool: &SqlitePool, link: &Link, msg: Message) -> R {
    let Some(from) = msg.from.clone() else { return Ok(vec![]) };
    ordinary_message(pool, msg, Some(link.clone()), link.locale, from).await
}

async fn ordinary_message(pool: &SqlitePool, msg: Message, existing: Option<Link>, loc: Locale, from: super::types::User) -> R {
    let chat_id = msg.chat.id;
    if msg.photo.is_some() || msg.document.is_some() {
        // A photo is not text: none of the text flow applies to it. An album arrives as one update per photo, so
        // only its first answers — the refusal branches included, since a two-photo album from an unlinked chat
        // should not get two invitations.
        let speak = repo::first_of_album(chat_id, msg.media_group_id.as_deref());
        let replies = match existing {
            None => vec![Reply::text(chat_id, render::unlinked_text(loc))],
            Some(link) if !link.consented => unconsented(pool, &link, loc).await?,
            Some(link) => {
                let caption = msg.caption.as_deref().filter(|text| incoming_image(&msg).is_some() && text.lines().count() >= 10);
                let template_like = if let Some(text) = caption {
                    let registry = MmRepository::registry(pool).await.map_err(err)?;
                    matchmaking_core::candidate_template_match(&registry, text).matched >= 10
                } else {
                    false
                };
                let mut replies = photo_message(pool, &link, &msg, loc, speak, template_like).await?;
                if let Some(text) = caption.filter(|_| template_like && repo::first_template_of_album(chat_id, msg.media_group_id.as_deref())) {
                    replies.extend(linked(pool, &link, text).await?);
                }
                return Ok(replies);
            }
        };
        return Ok(if speak { replies } else { vec![] });
    }
    let Some(text) = msg.text.as_deref().map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(vec![Reply::text(chat_id, loc.pick("Type your message in the chat and select Send. You can also send a profile photo. Voice messages work inside an introduction chat.", "پیام خود را در گفتگو تایپ و ارسال کنید. می‌توانید عکس پروفایل هم بفرستید. پیام صوتی فقط در گفتگوی معرفی پذیرفته می‌شود."))]);
    };
    if text.chars().count() > MAX_TEXT_CHARS {
        return Ok(vec![Reply::text(
            chat_id,
            loc.pick("That message is too long. Shorten it to fewer than 2,000 characters and send it again.", "این پیام خیلی طولانی است. آن را به کمتر از ۲۰۰۰ نویسه کوتاه کنید و دوباره بفرستید."),
        )]);
    }
    match existing {
        None => {
            if parse_command(text).is_some_and(|(cmd, _)| cmd == "cancel")
                && super::registration::cancel_ownership(pool, chat_id).await? {
                return Ok(vec![Reply::text(chat_id, loc.pick("Identity check canceled. Send /start to begin again.", "بررسی هویت لغو شد. برای شروع دوباره بفرستید:\n/start"))]);
            }
            let loc = if parse_command(text).is_some_and(|(cmd, arg)| matches!(cmd.as_str(), "start" | "menu") && arg.is_empty()) {
                super::registration::onboarding_locale(pool, chat_id, from.language_code.as_deref()).await?
            } else { loc };
            unlinked(pool, chat_id, from.id, from.username.as_deref(), loc, text).await
        },
        Some(link) if !link.consented => awaiting_consent(pool, &link, text).await,
        Some(link) => linked(pool, &link, text).await,
    }
}

/// A typed phone number as E.164, only when it is a valid Iranian mobile (`09xxxxxxxxx`, eleven digits).
pub(super) fn typed_phone(raw: &str) -> Option<String> {
    let text = normalize_digits(raw.trim());
    let digits: String = text.chars().filter(|c| c.is_ascii_digit()).collect();
    let national = if let Some(rest) = digits.strip_prefix("0098") {
        rest.to_string()
    } else if let Some(rest) = digits.strip_prefix("98") {
        rest.to_string()
    } else if let Some(rest) = digits.strip_prefix('0') {
        rest.to_string()
    } else {
        digits.clone()
    };
    if national.len() != 10 || !national.starts_with('9') {
        return None;
    }
    Some(format!("+98{national}"))
}

/// Store a photo sent by someone who is linked and has agreed to the notice, and reply as their matchmaker will.
///
/// Nothing is downloaded here: the row holds the Telegram file id and is `pending` until the downloader fills in
/// the bytes. Captions are ignored: a photo is kept exactly as received.
///
/// An album arrives as one update per photo, and the person should hear about it once. The album's first photo
/// leaves the single line in the inbox, and `speak` says whether this one is the one that gets the reply.
async fn photo_message(pool: &SqlitePool, link: &Link, msg: &Message, loc: Locale, speak: bool, skip_prompt: bool) -> R {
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
    // Whether this photo is the one that answers for the album: the first photo that is actually kept. An album
    // that opens with a duplicate still gets its one acknowledgment, on the first new photo.
    let mut kept = false;
    let mut appended_id: Option<String> = None;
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
            ack_message_id: None,
            created_at: repo::now_str(),
        };
        // `append` reads the count and the next slot in one transaction, so it is also what enforces the limit.
        let Some(stored) = PhotoRepo::append(pool, &photo).await.map_err(err)? else {
            return say(Reply::text(chat_id, render::photo_limit_text(loc, MAX_PHOTOS_PER_PROFILE as u32)));
        };
        appended_id = Some(stored.id.clone());
        MmRepository::audit(pool, "telegram_photo", "profile", &link.profile_id, Some("1 photo")).await;
        // The inbox shows one line per album, not one per photo, and only for a photo that was kept.
        kept = repo::first_kept_of_album(chat_id, msg.media_group_id.as_deref());
        if kept {
            repo::add_inbound_message(pool, &link.profile_id, render::photo_inbox_marker(), None).await.map_err(err)?;
        } else if let Some(group) = msg.media_group_id.as_deref() {
            // Another photo of an album that was already acknowledged: join the same acknowledgment message so the
            // downloader can report the whole album's outcome in one edit.
            let ack = match repo::album_ack(chat_id, group) {
                Some(id) => Some(id),
                None => PhotoRepo::recent_ack(pool, &link.profile_id).await.map_err(err)?,
            };
            if let Some(ack) = ack {
                PhotoRepo::set_ack_message_id(pool, &stored.id, ack).await.map_err(err)?;
            }
        }
    }
    // During the registration photo step, a received photo unlocks the Continue button.
    if !skip_prompt && super::registration::collecting(pool, chat_id).await.map_err(err)? {
        if let Some(st) = repo::get_state(pool, chat_id).await.map_err(err)? {
            if state_str(&st, "step").as_deref() == Some("photo") {
                let kb = vec![vec![button(render::registration_photo_continue_button(loc), "reg:photo:done")]];
                return say(Reply::with_keyboard(chat_id, render::registration_photo_prompt(loc, true), kb));
            }
        }
    }
    if kept {
        let photo_ids: Vec<String> = appended_id.into_iter().collect();
        return Ok(vec![Reply::PhotoAck {
            chat_id,
            media_group_id: msg.media_group_id.clone(),
            photo_ids,
            text: render::photo_received_text(loc),
        }]);
    }
    Ok(vec![])
}

fn consent_prompt(chat_id: i64, loc: Locale) -> Reply {
    Reply::with_keyboard(
        chat_id,
        render::consent_text(loc),
        vec![vec![button(loc.pick("I agree", "موافقم"), "consent:y"), button(loc.pick("No, thanks.", "نه، ممنون."), "consent:n")]],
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
                    Ok(()) => {
                        sqlx::query("DELETE FROM mm_telegram_state WHERE chat_id = ? AND json_extract(state, '$.flow') = 'onboarding_locale'")
                            .bind(chat_id).execute(pool).await.map_err(err)?;
                        Ok(vec![consent_prompt(chat_id, loc)])
                    }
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
        Some((cmd, arg)) if matches!(cmd.as_str(), "start" | "menu") && arg.is_empty() => {
            super::registration::start(pool, chat_id, user_id, username, loc).await
        }
        Some((cmd, _)) if cmd == "help" => Ok(vec![Reply::text(chat_id, render::help_text(loc))]),
        _ => Ok(vec![Reply::text(chat_id, render::unlinked_text(loc))]),
    }
}

async fn awaiting_consent(pool: &SqlitePool, link: &Link, text: &str) -> R {
    let chat_id = link.chat_id;
    // A registration in progress owns this chat's consent: a duplicate `/start` (or any other text) resumes the
    // wizard instead of drifting back to the generic notice.
    if super::registration::active(pool, chat_id).await.map_err(err)? {
        if let Some((cmd, _)) = parse_command(text) {
            if cmd == "stop" || cmd == "unlink" {
                return super::registration::stop(pool, link).await;
            }
            if cmd == "language" {
                return Ok(vec![Reply::with_keyboard(chat_id, render::language_prompt_text(), language_keyboard())]);
            }
        }
        return super::registration::resume(pool, link).await;
    }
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

/// The reply to a photo or contact from a chat that has not consented: resume an in-progress registration, else show
/// the generic notice.
async fn unconsented(pool: &SqlitePool, link: &Link, loc: Locale) -> R {
    if super::registration::active(pool, link.chat_id).await.map_err(err)? {
        super::registration::resume(pool, link).await
    } else {
        Ok(vec![consent_prompt(link.chat_id, loc)])
    }
}

pub(super) async fn load_profile(pool: &SqlitePool, id: &str) -> Result<StoredProfile, String> {
    MmRepository::get_profile(pool, id).await.map_err(err)?.ok_or_else(|| "Profile not found".to_string())
}

async fn template_wait(pool: &SqlitePool, link: &Link, state: &Json) -> Result<String, String> {
    let Some(id) = state["job"].as_i64() else { return Ok(render::template_busy(link.locale).into()) };
    let progress: Option<(i64, i64, Option<String>)> = sqlx::query_as(
        "SELECT progress, read_count, outcome FROM mm_candidate_jobs WHERE id=? AND chat_id=? AND profile_id=?",
    ).bind(id).bind(link.chat_id).bind(&link.profile_id).fetch_optional(pool).await.map_err(err)?;
    Ok(match progress {
        Some((percent, count, outcome)) => render::template_progress(link.locale, percent.clamp(0, 100) as u8, count.max(0) as usize, outcome.as_deref()),
        None => render::template_busy(link.locale).into(),
    })
}

async fn linked(pool: &SqlitePool, link: &Link, text: &str) -> R {
    let chat_id = link.chat_id;
    if let Some(state) = repo::get_state(pool, chat_id).await.map_err(err)? {
        if state["flow"] == "template_ai" {
            let command = parse_command(text);
            let name = command.as_ref().map(|(name, _)| name.as_str());
            if let Some(id) = state["job"].as_i64() {
                if name == Some("cancel") {
                    if super::candidate_jobs::interrupt(pool, id, "cancelled").await? {
                        repo::clear_state(pool, chat_id).await.map_err(err)?;
                        return Ok(vec![Reply::text(chat_id, link.locale.pick(
                            "Reading stopped. Send /start to continue with the questions.",
                            "خواندن متوقف شد؛ برای ادامه پرسش‌ها این دستور را بفرستید:\n/start",
                        ))]);
                    }
                } else if name.is_none() || matches!(name, Some("start" | "menu")) {
                    if super::candidate_jobs::interrupt(pool, id, "stale").await? {
                        repo::clear_state(pool, chat_id).await.map_err(err)?;
                        let mut replies = vec![Reply::text(chat_id, render::template_progress(link.locale, 100, 0, Some("stale")))];
                        replies.extend(super::registration::continue_after_template(pool, link).await?);
                        return Ok(replies);
                    }
                    if super::candidate_jobs::finished_outcome(pool, id).await?.is_some()
                        && repo::get_state(pool, chat_id).await.map_err(err)?.as_ref() == Some(&state)
                    {
                        return super::registration::continue_after_template(pool, link).await;
                    }
                }
            }
            if !matches!(name, Some("stop" | "unlink")) {
                return Ok(vec![Reply::text(chat_id, template_wait(pool, link, &state).await?)]);
            }
        }
    }
    if let Some((cmd, arg)) = parse_command(text) {
        // `/start` mid-registration must not wipe the wizard: it resumes it instead.
        let state = repo::get_state(pool, chat_id).await.map_err(err)?;
        let resuming = matches!(cmd.as_str(), "start" | "menu") && super::registration::active(pool, chat_id).await.map_err(err)?
            || cmd == "menu" && state.as_ref().is_some_and(super::registration::is_wizard);
        if !matches!(cmd.as_str(), "cancel" | "template" | "edit") && !resuming
            && !state.is_some_and(|state| state["paused"] == true) {
            repo::clear_state(pool, chat_id).await.map_err(err)?;
        }
        return command(pool, link, &cmd, &arg).await;
    }
    // A pasted template is many labelled lines; a real match keeps at least twenty-one of the twenty-five slots.
    // Anything shorter cannot be it, so ordinary messages skip the match and the registry load.
    if text.lines().count() >= 10 {
        let registry = MmRepository::registry(pool).await.map_err(err)?;
        let comparison = matchmaking_core::candidate_template_match(&registry, text);
        if comparison.differences() <= matchmaking_core::TEMPLATE_TOLERANCE {
            return super::template::apply(pool, link, text).await;
        }
        if comparison.matched >= 10 {
            return Ok(vec![Reply::text(chat_id, link.locale.pick(
                "This looks like a profile, but it doesn't fit the template. Please use the template below or answer the questions.",
                "به نظر می‌رسد پروفایل فرستاده‌اید، اما با قالب جور نیست. لطفاً از قالب زیر استفاده کنید یا به پرسش‌ها پاسخ دهید.",
            )), Reply::text(chat_id, render::profile_template_text(link.locale))]);
        }
    }
    if let Some(state) = repo::get_state(pool, chat_id).await.map_err(err)?.filter(|state| state["paused"] != true) {
        return flow_text(pool, link, state, text).await;
    }
    // Free text: it goes to the matchmaker.
    repo::add_inbound_message(pool, &link.profile_id, text, None).await.map_err(err)?;
    // And, when the reply step is on and the AI gate is open, the agent may look at it as quoted untrusted data.
    // A queuing problem must never lose the message the matchmaker already has.
    if let Err(e) = crate::agent::note_inbound(pool, &link.profile_id, text).await {
        log::warn!("could not queue an inbound reply for the assistant: {e}");
    }
    let text = link.locale.pick("Sent to your matchmaker", "برای مشاورتان ارسال شد");
    let reply = if super::chat_targets::has_chats(pool, link).await.unwrap_or(false) {
        Reply::with_keyboard(chat_id, text, vec![vec![button(link.locale.pick("Switch chat", "تغییر گفتگو"), "talk:list")]])
    } else {
        Reply::text(chat_id, text)
    };
    Ok(vec![reply])
}

async fn command(pool: &SqlitePool, link: &Link, cmd: &str, arg: &str) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    match cmd {
        "start" => {
            let mut replies = if super::registration::active(pool, chat_id).await.map_err(err)? {
                super::registration::resume(pool, link).await?
            } else if repo::get_state(pool, chat_id).await.map_err(err)?.is_some_and(|state| state["paused"] == true) {
                start_edit(pool, link).await?
            } else {
                super::home::open(pool, link, None).await?
            };
            let has_pending: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM mm_activity WHERE audience = 'candidate' AND profile_id = ? AND status = 'open' AND delivery_state IN ('pending', 'failed'))")
                .bind(&link.profile_id).fetch_one(pool).await.map_err(err)?;
            if has_pending {
                replies.extend(super::home::inbox(pool, link, None).await?);
            }
            Ok(replies)
        }
        "menu" => {
            if let Some(state) = repo::get_state(pool, chat_id).await.map_err(err)?.filter(super::registration::is_wizard) {
                super::registration::pause_wizard(pool, chat_id, state).await?;
            } else if super::registration::active(pool, chat_id).await.map_err(err)? {
                return super::registration::resume(pool, link).await;
            }
            super::home::open(pool, link, None).await
        }
        "inbox" => super::home::inbox(pool, link, None).await,
        "chats" => super::chat_targets::picker(pool, link, loc.pick("Chats", "گفتگوها")).await,
        "template" => Ok(vec![Reply::with_keyboard(chat_id, render::profile_template_text(loc), vec![super::home::navigation(loc, "home:profile")])]),
        "help" => Ok(vec![Reply::with_keyboard(chat_id, render::help_text(loc), vec![super::home::back_row(loc)])]),
        "language" => Ok(vec![super::home::settings_detail(link, None, "lang")]),
        "cancel" => {
            repo::clear_state(pool, chat_id).await.map_err(err)?;
            if super::chat_targets::cancel(pool, chat_id).await? {
                return Ok(vec![Reply::text(chat_id, loc.pick("You’re now chatting with your matchmaker.", "اکنون با مشاور شما گفتگو می‌کنید."))]);
            }
            Ok(vec![Reply::text(chat_id, loc.pick("Canceled.", "لغو شد."))])
        }
        "profile" => super::home::profile_screen(pool, link, None).await,
        "edit" => Ok(super::home::with_navigation(start_edit(pool, link).await?, link, "home:profile")),
        "preferences" => preferences_page(pool, link, 0).await,
        "introductions" | "matches" => show_matches(pool, link, 0).await,
        "questionnaires" => show_questionnaires(pool, link, 0).await,
        "match" => Ok(super::home::with_navigation(open_match_by_number(pool, link, arg).await?, link, "home:matches")),
        "status" => Ok(super::home::with_navigation(show_status(pool, link).await?, link, "home:menu")),
        "settings" => Ok(vec![super::home::settings(link, None)]),
        "stop" => {
            if super::registration::active(pool, chat_id).await.map_err(err)? {
                return super::registration::stop(pool, link).await;
            }
            repo::set_notifications(pool, &link.profile_id, false).await.map_err(err)?;
            Ok(vec![Reply::text(
                chat_id,
                loc.pick(
                    "I will not send you notifications any more. Send /resume to turn them back on. You can still use the commands.",
                    "دیگر برایتان اعلان نمی‌فرستم. هنوز می‌توانید از دستورها استفاده کنید. برای روشن کردن دوباره اعلان‌ها:\n/resume",
                ),
            )])
        }
        "resume" => {
            repo::set_notifications(pool, &link.profile_id, true).await.map_err(err)?;
            Ok(vec![Reply::text(chat_id, loc.pick("Notifications are on again.", "اعلان‌ها دوباره روشن شد."))])
        }
        "unlink" => Ok(vec![super::home::settings_detail(link, None, "unlink")]),
        "forget" => Ok(vec![super::home::settings_detail(link, None, "forget")]),
        _ => Ok(vec![Reply::text(chat_id, loc.pick("That command isn’t recognized. Send /help to see the available commands.", "این دستور شناخته نشد. برای دیدن دستورها:\n/help"))]),
    }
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

pub(super) async fn waiting_counts(pool: &SqlitePool, link: &Link) -> Result<(usize, usize), String> {
    let introductions = visible_matches(pool, &link.profile_id).await?.iter().filter(|entry|
        entry.status == MatchStatus::IntroductionProposed && my_side(entry, &link.profile_id).1 == Interest::Unknown
    ).count();
    let questionnaires = qrepo::open_responses(pool, &link.profile_id).await.map_err(err)?.len();
    Ok((introductions, questionnaires))
}

pub(super) async fn show_matches(pool: &SqlitePool, link: &Link, requested: usize) -> R {
    let loc = link.locale;
    let ms = visible_matches(pool, &link.profile_id).await?;
    if ms.is_empty() {
        let profile = load_profile(pool, &link.profile_id).await?;
        let registry = MmRepository::registry(pool).await.map_err(err)?;
        let context = completion_ctx(pool, &link.profile_id).await?;
        let mut keyboard = Vec::new();
        if !profile.profile.completion_report(&registry, &context).is_complete() {
            keyboard.push(vec![button(loc.pick("Complete profile", "تکمیل پروفایل"), "home:edit")]);
        }
        keyboard.push(super::home::back_row(loc));
        return Ok(vec![Reply::with_keyboard(link.chat_id, loc.pick(
            "No introductions yet. Your matchmaker will message you here when there’s someone to meet.",
            "هنوز معرفی‌ای ندارید. وقتی فردی برای آشنایی باشد، مشاورتان اینجا به شما پیام می‌دهد.",
        ), keyboard)]);

    }
    let mut text = String::from(loc.pick("<b>Your introductions</b>\n", "<b>معرفی‌های شما</b>\n"));
    let mut buttons = vec![];
    let page = super::home::Page::new(requested, ms.len());
    for (i, m) in ms.iter().enumerate().filter(|(index, _)| page.range().contains(index)) {
        let (_, mine, other) = my_side(m, &link.profile_id);
        let name = other_name(pool, &other, link.locale).await?;
        text.push_str(&format!("{}. {} - {}\n", num(loc, i + 1), render::user_text(loc, &name), render::friendly_status(loc, m.status, mine != Interest::Unknown, &name)));
        if m.status == MatchStatus::BothInterested && super::match_chat::is_open(pool, &m.id).await.map_err(err)? {
            buttons.push(button(format!("{} ({})", loc.pick("Chat with the other person", "گفتگو با طرف مقابل"), num(loc, i + 1)), format!("talk:{}", m.id)));
        } else {
            buttons.push(button(format!("{} {}", loc.pick("Open", "باز کردن"), num(loc, i + 1)), format!("match:open:{}", m.id)));
        }
    }
    let mut keyboard = rows(buttons, 3);
    keyboard.extend(page.controls("matches", loc));
    keyboard.push(super::home::back_row(loc));
    Ok(vec![Reply::with_keyboard(link.chat_id, text, keyboard)])
}

async fn open_match_by_number(pool: &SqlitePool, link: &Link, arg: &str) -> R {
    let ms = visible_matches(pool, &link.profile_id).await?;
    match arg.trim().parse::<usize>().ok().and_then(|n| n.checked_sub(1)).and_then(|i| ms.get(i)) {
        Some(m) => open_match(pool, link, m).await,
        None => Ok(vec![Reply::text(
            link.chat_id,
            link.locale.pick(
                "Send /matches to see your introductions, then /match followed by a number.",
                "برای دیدن شماره معرفی‌ها:\n/introductions\nبرای باز کردن معرفی، دستور و شماره را بفرستید؛ مثلاً:\n/match ۱",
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
    let keyboard = if awaiting {
        Some(notify::intro_keyboard(loc, &m.id))
    } else if m.status == MatchStatus::BothInterested {
        Some(super::match_chat::keyboard(&m.id, super::match_chat::is_open(pool, &m.id).await.map_err(err)?, link.locale))
    } else if matches!(
        m.status,
        MatchStatus::ContactExchanged | MatchStatus::Conversation | MatchStatus::Meeting | MatchStatus::Feedback
    ) {
        Some(outcome_keyboard(loc, &m.id))
    } else {
        None
    };
    let mut out = Vec::new();
    let photos = repo::shareable_photo_ids(pool, &other).await.map_err(err)?;
    if !photos.is_empty() {
        out.push(Reply::photos(link.chat_id, other.clone(), photos));
    }
    let mut keyboard = keyboard.unwrap_or_default();
    keyboard.push(super::home::navigation(loc, "home:matches"));
    out.push(Reply::with_keyboard(link.chat_id, text, keyboard));
    Ok(out)
}

/// The four states a person can report after an introduction has been delivered. Each is a lifecycle move and is
/// checked before it is recorded; an illegal move answers with an explanation rather than failing silently.
pub(super) fn outcome_keyboard(loc: Locale, match_id: &str) -> Keyboard {
    vec![
        vec![
            button(loc.pick("We met", "آشنا شدیم"), format!("outcome:met:{match_id}")),
            button(loc.pick("Not interested", "علاقه‌ای ندارم"), format!("outcome:no:{match_id}")),
        ],
        vec![
            button(loc.pick("In conversation", "در حال گفتگو"), format!("outcome:talking:{match_id}")),
            button(loc.pick("We reached a conclusion", "به نتیجه رسیدیم"), format!("outcome:done:{match_id}")),
        ],
    ]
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
                Locale::Fa => format!("پروفایل: {percent}٪ کامل است \nبرای تکمیل پروفایل: /edit\n"),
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

pub(super) async fn show_questionnaires(pool: &SqlitePool, link: &Link, requested: usize) -> R {
    let loc = link.locale;
    let open = qrepo::open_responses(pool, &link.profile_id).await.map_err(err)?;
    if open.is_empty() {
        return Ok(vec![Reply::with_keyboard(
            link.chat_id,
            loc.pick(
                "You have no questionnaires waiting. Your matchmaker will tell you if there is one.",
                "پرسشنامه‌ای در انتظار شما نیست. اگر پرسشنامه‌ای باشد مشاورتان خبر می‌دهد.",
            ),
            vec![super::home::back_row(loc)],
        )]);
    }
    let mut text = String::from(loc.pick(
        "<b>Questionnaires</b>\nThere are no right or wrong answers. You can stop at any time and continue later with /questionnaires.\n",
        "<b>پرسشنامه‌ها</b>\nپاسخ درست یا غلط وجود ندارد. هر زمان بخواهید می‌توانید متوقف شوید و بعداً ادامه دهید. برای ادامه: /questionnaires\n",
    ));
    let mut buttons = vec![];
    let page = super::home::Page::new(requested, open.len());
    for response in open.iter().enumerate().filter(|(index, _)| page.range().contains(index)).map(|(_, response)| response) {
        let inst = qservice::instrument_for(pool, response).await?;
        let progress = match loc {
            Locale::En => format!("{} of {} answered", response.answers.len(), inst.items.len()),
            Locale::Fa => format!("{} از {} پاسخ داده شده", num(loc, response.answers.len()), num(loc, inst.items.len())),
        };
        text.push_str(&format!("• {} ({})\n", render::user_text(loc, &inst.name), progress));
        let verb = if response.answers.is_empty() { loc.pick("Start", "شروع") } else { loc.pick("Continue", "ادامه") };
        buttons.push(button(format!("{}: {}", verb, inst.name), format!("q:start:{}", response.id)));
    }
    let mut keyboard: Keyboard = buttons.into_iter().map(|button| vec![button]).collect();
    keyboard.extend(page.controls("q", loc));
    keyboard.push(super::home::back_row(loc));
    Ok(vec![Reply::with_keyboard(link.chat_id, text, keyboard)])
}

/// The next unanswered question as a message with one button per scale point.
async fn ask_question(pool: &SqlitePool, chat_id: i64, loc: Locale, r: &qrepo::ResponseRow) -> R {
    let inst = qservice::instrument_for_locale(pool, r, loc).await?;
    let Some((idx, item)) = matchmaking_core::next_item(&inst, &r.answers) else {
        return Ok(vec![Reply::text(chat_id, loc.pick("You’ve answered every question.", "به همه پرسش‌ها پاسخ دادید."))]);
    };
    let position = match loc {
        Locale::En => format!("Question {} of {}", idx + 1, inst.items.len()),
        Locale::Fa => format!("پرسش {} از {}", num(loc, idx + 1), num(loc, inst.items.len())),
    };
    let mut text = format!("<b>{}</b>\n{}\n\n{}\n\n", render::user_text(loc, &inst.name), position, render::user_text(loc, &item.text));
    let count = i64::from(inst.scale.max) - i64::from(inst.scale.min) + 1;
    let labeled = (1..=5).contains(&count) && inst.scale.labels.len() == count as usize
        && inst.scale.labels.iter().all(|label| !label.trim().is_empty() && label.chars().count() <= 24);
    if !labeled {
        for (index, label) in inst.scale.labels.iter().enumerate() {
            text.push_str(&format!("{} = {}\n", num(loc, inst.scale.min + index as i32), render::user_text(loc, label)));
        }
    }
    let buttons: Vec<InlineButton> = (inst.scale.min..=inst.scale.max).enumerate().map(|(index, value)| {
        let number = num(loc, value);
        let label = if labeled { format!("{number} · {}", inst.scale.labels[index]) } else { number };
        button(label, format!("q:a:{}:{}:{}", r.id, idx, value))
    }).collect();
    let mut keyboard = if labeled { rows(buttons, 1) } else { vec![buttons] };
    keyboard.push(vec![button(loc.pick("Pause", "توقف موقت"), format!("q:pause:{}", r.id))]);
    keyboard.push(super::home::navigation(loc, "home:q"));
    Ok(vec![Reply::with_keyboard(chat_id, text, keyboard)])
}

async fn questionnaire_callback(pool: &SqlitePool, link: &Link, cb_id: &str, rest: &str, message_id: Option<i64>) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    let mut parts = rest.split(':');
    let (kind, id) = (parts.next().unwrap_or(""), parts.next().and_then(|v| v.parse::<i64>().ok()));
    let Some(id) = id else { return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Questionnaire, loc)) };
    // Never trust the button: the response must exist, belong to this person and still be open.
    let Some(r) = qrepo::get_response(pool, id).await.map_err(err)?.filter(|r| r.profile_id == link.profile_id && r.status != "complete") else {
        return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Questionnaire, loc));
    };
    match kind {
        "pause" => {
            let changed = sqlx::query("UPDATE mm_questionnaire_responses SET status='paused' WHERE id=? AND profile_id=? AND status NOT IN ('complete','paused')")
                .bind(id).bind(&link.profile_id).execute(pool).await.map_err(err)?;
            if changed.rows_affected() != 1 { return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Questionnaire, loc)); }
            Ok(vec![done(cb_id), Reply::menu(chat_id, message_id,
                loc.pick("Questionnaire paused. Resume it from Questionnaires.", "پرسشنامه متوقف شد. از بخش پرسشنامه‌ها ادامه دهید."),
                vec![vec![button(loc.pick("Back to menu", "بازگشت به منو"), "home:menu")]])])
        }
        "start" => {
            if r.status == "paused" {
                sqlx::query("UPDATE mm_questionnaire_responses SET status=CASE WHEN started_at IS NULL THEN 'assigned' ELSE 'in_progress' END WHERE id=? AND profile_id=? AND status='paused'")
                    .bind(id).bind(&link.profile_id).execute(pool).await.map_err(err)?;
            }
            let mut out = vec![done(cb_id)];
            out.extend(super::home::menu_from(ask_question(pool, chat_id, loc, &r).await?, link, message_id));
            Ok(out)
        }
        "a" => {
            if r.status == "paused" { return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Questionnaire, loc)); }
            let (Some(idx), Some(val)) = (parts.next().and_then(|v| v.parse::<usize>().ok()), parts.next().and_then(|v| v.parse::<i32>().ok())) else {
                return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Questionnaire, loc));
            };
            let inst = qservice::instrument_for(pool, &r).await?;
            if !(inst.scale.min..=inst.scale.max).contains(&val) {
                return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Questionnaire, loc));
            }
            // The tapped question must be the one currently waiting: a second tap or an old message changes nothing.
            let current = matchmaking_core::next_item(&inst, &r.answers);
            let Some((cur_idx, item)) = current.filter(|(i, _)| *i == idx) else {
                return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Questionnaire, loc));
            };
            let item_id = item.id.clone();
            let _ = cur_idx;
            let outcome = match qservice::record_answer_for(pool, id, &item_id, val, loc).await {
                Ok(o) => o,
                Err(error) => return Err(error),
            };
            let mut out = vec![done(cb_id)];
            if outcome.completed {
                // Scores are not shown here: they are for the matchmaker, who can put them in context.
                out.push(Reply::menu(
                    chat_id,
                    message_id,
                    loc.pick(
                        "Thank you, you have finished this questionnaire. Your matchmaker will go through the results with you.",
                        "ممنون، این پرسشنامه را تمام کردید. مشاورتان نتایج را همراه شما مرور می‌کند.",
                    ),
                    vec![vec![button(loc.pick("Back to menu", "بازگشت به منو"), "home:menu")]],
                ));
            } else {
                let fresh = qrepo::get_response(pool, id).await.map_err(err)?.ok_or("Response not found")?;
                out.extend(super::home::menu_from(ask_question(pool, chat_id, loc, &fresh).await?, link, message_id));
            }
            Ok(out)
        }
        _ => Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Questionnaire, loc)),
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
pub(crate) async fn completion_ctx(pool: &SqlitePool, profile_id: &str) -> Result<matchmaking_core::CompletionContext, String> {
    let ids = MmRepository::big5_applicable_profile_ids(pool).await.map_err(err)?;
    let photos = MmRepository::photo_counts(pool).await.map_err(err)?;
    Ok(matchmaking_core::CompletionContext {
        big5_applies: ids.contains(profile_id),
        photo_count: photos.get(profile_id).copied().unwrap_or(0),
    })
}

fn child_state(
    flow: &str,
    queue: Vec<String>,
    rows: &[std::collections::BTreeMap<String, Value>],
    row: usize,
    sub: usize,
    count: usize,
    section: Json,
    sections: Json,
) -> Json {
    json!({
        "flow": flow,
        "section": section,
        "sections": sections,
        "queue": queue,
        "current": "children",
        "rev": uuid::Uuid::new_v4().simple().to_string(),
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
            let kb = rows(opts.iter().enumerate().map(|(i, o)| button(option_label(sub, o, loc), format!("edit:c:{i}"))).collect(), 2);
            Reply::with_keyboard(chat_id, text, kb)
        }
        FieldKind::Bool => Reply::with_keyboard(
            chat_id,
            format!("{text}{}", loc.pick("Yes or no?", "بله یا خیر؟")),
            vec![vec![button(loc.pick("Yes", "بله"), "edit:b:1"), button(loc.pick("No", "خیر"), "edit:b:0")]],
        ),
        FieldKind::Number => Reply::with_keyboard(chat_id, format!("{text}{}", loc.pick("Send a number.", "یک عدد بفرستید.")), vec![]),
        _ => {
            let kb = vec![vec![button(render::exit_wizard_button(loc), "edit:exit")]];
            Reply::with_keyboard(chat_id, format!("{text}{}", loc.pick("Type your answer.", "پاسخ خود را بنویسید.")), kb)
        }
    }
}

/// Begin the staged child-record editor. The count is derived from the rows, so rows are collected one at a time
/// and the person is asked whether to add another after each one.
pub(super) fn resume_child_editor(link: &Link, registry: &FieldRegistry, state: &Json) -> Option<Reply> {
    let child = state.get("child")?;
    let row = child["row"].as_u64()? as usize;
    let sub = child["sub"].as_u64()? as usize;
    let count = child["count"].as_u64()? as usize;
    let parent = registry.get("children")?;
    let FieldKind::Records(fields) = &parent.kind else { return None };
    let mut reply = if row >= child["rows"].as_array()?.len() {
        Reply::with_keyboard(link.chat_id, link.locale.pick("Add another child?", "فرزند دیگری هم هست؟"),
            vec![vec![button(link.locale.pick("Add another child", "افزودن فرزند دیگر"), "edit:childmore:1"),
                button(link.locale.pick("Finish adding children", "پایان افزودن فرزندان"), "edit:childmore:0")]])
    } else {
        ask_child_field(link.chat_id, link.locale, parent, fields.get(sub)?, row, count)
    };
    if let Reply::Send { text, keyboard, .. } = &mut reply {
        let loc = link.locale;
        let position = if row >= child["rows"].as_array()?.len() { String::new() } else {
            format!(" · {} {} {} {}", loc.pick("Question", "پرسش"), num(loc, sub + 1), loc.pick("of", "از"), num(loc, fields.len()))
        };
        let section = state["section"].as_u64().map(|value| value as usize).unwrap_or_else(|| super::registration::section_of("children"));
        *text = format!("<b>{}</b>{position}\n{text}", render::esc(render::section_title(loc, section)));
        let keyboard = keyboard.get_or_insert_with(Vec::new);
        keyboard.retain(|buttons| !buttons.iter().any(|button| button.callback_data == "edit:exit"));
        keyboard.push(vec![button(render::back_button(loc), "edit:back"), button(loc.pick("Skip", "رد کردن"), "edit:skip"), button(render::exit_wizard_button(loc), "edit:exit")]);
        if let Some(revision) = state["rev"].as_str() {
            for action in keyboard.iter_mut().flatten() {
                if let Some(data) = action.callback_data.strip_prefix("edit:") {
                    action.callback_data = format!("edit:{revision}:{data}");
                }
            }
        }
    }
    Some(reply)
}

async fn start_child_editor(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, flow: &str, queue: Vec<String>) -> R {
    let def = reg.get("children").ok_or("children field missing")?.clone();
    let FieldKind::Records(subs) = &def.kind else { return Ok(vec![]) };
    let p = load_profile(pool, &link.profile_id).await?;
    let mut rows: Vec<std::collections::BTreeMap<String, Value>> = match p.profile.get("children") {
        Some(Value::Records(r)) => r.clone(),
        _ => vec![],
    };
    if subs.is_empty() {
        return advance_after_child(pool, link, reg, flow, queue, json!(0), Json::Null, vec![]).await;
    }
    let row = rows.len();
    rows.push(std::collections::BTreeMap::new());
    let count = row + 1;
    let prev = repo::get_state(pool, link.chat_id).await.map_err(err)?;
    let section = prev.as_ref().and_then(|s| s.get("section")).cloned().unwrap_or(json!(0));
    let sections = prev.as_ref().and_then(|s| s.get("sections")).cloned().unwrap_or(Json::Null);
    let state = child_state(flow, queue, &rows, row, 0, count, section, sections);
    repo::set_state(pool, link.chat_id, &state).await.map_err(err)?;
    Ok(resume_child_editor(link, reg, &state).into_iter().collect())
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
    st["rev"] = json!(uuid::Uuid::new_v4().simple().to_string());
    if next_sub >= subs.len() {
        next_row += 1;
        next_sub = 0;
    }
    if next_sub == 0 && next_row >= count {
        // This child is complete. Ask whether there is another one instead of finishing outright.
        st["child"]["rows"] = serde_json::to_value(&rows).unwrap_or(Json::Null);
        st["child"]["row"] = json!(next_row);
        st["child"]["sub"] = json!(0);
        st["child"]["count"] = json!(next_row + 1);
        repo::set_state(pool, link.chat_id, &st).await.map_err(err)?;
        return Ok(resume_child_editor(link, reg, &st).into_iter().collect());
    }
    st["child"]["rows"] = serde_json::to_value(&rows).unwrap_or(Json::Null);
    st["child"]["row"] = json!(next_row);
    st["child"]["sub"] = json!(next_sub);
    repo::set_state(pool, link.chat_id, &st).await.map_err(err)?;
    Ok(resume_child_editor(link, reg, &st).into_iter().collect())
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
    derive_after_save(&mut p.profile, "children");
    MmRepository::update_profile_data(pool, &p.profile).await.map_err(super::engine::save_error)?;
    MmRepository::audit_as(pool, actor, "update", "profile", &link.profile_id, Some("children")).await;
    let flow = state_str(&st, "flow").unwrap_or_else(|| "edit".to_string());
    let queue = state_list(&st, "queue");
    let section = st.get("section").cloned().unwrap_or(json!(0));
    let sections = st.get("sections").cloned().unwrap_or(Json::Null);
    advance_after_child(pool, link, reg, &flow, queue, section, sections, vec![]).await
}

async fn advance_after_child(
    pool: &SqlitePool,
    link: &Link,
    reg: &FieldRegistry,
    flow: &str,
    queue: Vec<String>,
    section: Json,
    sections: Json,
    out: Vec<Reply>,
) -> R {
    // `advance` removes the current question (`children`) itself; removing it here would skip the next field.
    let current = queue.first().cloned();
    let st = json!({"flow": flow, "section": section, "sections": sections, "queue": queue, "current": current, "multi": []});
    Box::pin(super::registration::advance(pool, link, reg, &st, out)).await
}

async fn child_text(pool: &SqlitePool, link: &Link, st: Json, text: &str) -> R {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let def = reg.get("children").cloned().ok_or("children field missing")?;
    let FieldKind::Records(subs) = &def.kind else { return Ok(vec![]) };
    let sub = st["child"]["sub"].as_u64().unwrap_or(0) as usize;
    let Some(sd) = subs.get(sub) else { return Ok(vec![]) };
    let Some(value) = parse_typed(sd, text) else {
        let mut replies = vec![Reply::text(link.chat_id, super::registration::invalid_answer(sd, link.locale))];
        replies.extend(resume_child_editor(link, &reg, &st));
        return Ok(replies);
    };
    apply_child_value(pool, link, &reg, st, value).await
}

async fn child_callback(pool: &SqlitePool, link: &Link, cb_id: &str, rest: &str, st: Json, mut out: Vec<Reply>) -> R {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let def = reg.get("children").cloned().ok_or("children field missing")?;
    let FieldKind::Records(subs) = &def.kind else { return Ok(out) };
    if let Some(flag) = rest.strip_prefix("childmore:") {
        let mut rows: Vec<std::collections::BTreeMap<String, Value>> =
            st["child"]["rows"].as_array().map(|a| a.iter().filter_map(|v| serde_json::from_value(v.clone()).ok()).collect()).unwrap_or_default();
        if flag == "1" {
            let row = rows.len();
            rows.push(std::collections::BTreeMap::new());
            let mut st = st.clone();
            st["child"]["rows"] = serde_json::to_value(&rows).unwrap_or(Json::Null);
            st["child"]["row"] = json!(row);
            st["child"]["sub"] = json!(0);
            st["child"]["count"] = json!(row + 1);
            st["rev"] = json!(uuid::Uuid::new_v4().simple().to_string());
            repo::set_state(pool, link.chat_id, &st).await.map_err(err)?;
            out.extend(resume_child_editor(link, &reg, &st));
            return Ok(out);
        }
        return finish_child_editor(pool, link, &reg, st, rows).await;
    }
    let sub = st["child"]["sub"].as_u64().unwrap_or(0) as usize;
    let Some(sd) = subs.get(sub) else { return Ok(out) };
    let value: Option<Value> = match (rest.split_once(':'), &sd.kind) {
        (Some(("c", i)), FieldKind::Choice(opts)) => i.parse::<usize>().ok().and_then(|i| opts.get(i)).map(|o| Value::Text(o.clone())),
        (Some(("b", v)), FieldKind::Bool) => Some(Value::Bool(v == "1")),
        _ if rest == "na" && matches!(sd.kind, FieldKind::Text) => Some(Value::Text(not_applicable_phrase(link.locale).to_string())),
        _ => None,
    };
    let Some(value) = value else {
        out.push(Reply::text(link.chat_id, link.locale.pick("Select an answer from the buttons.", "پاسخ را از دکمه‌ها انتخاب کنید.")));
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

pub(super) async fn start_edit(pool: &SqlitePool, link: &Link) -> R {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    if let Some(state) = repo::get_state(pool, link.chat_id).await.map_err(err)?.filter(|state| state["paused"] == true) {
        return super::registration::resume_paused(pool, link, &reg, state).await;
    }
    let p = load_profile(pool, &link.profile_id).await?;
    // A registration in progress keeps its guided wizard; anything else gets the six-section picker.
    if p.status == "draft" && super::registration::collecting(pool, link.chat_id).await.map_err(err)? {
        if let Some(st) = repo::get_state(pool, link.chat_id).await.map_err(err)? {
            if state_str(&st, "flow").as_deref() == Some("register") {
                return super::registration::resume(pool, link).await;
            }
        }
        return super::registration::begin_wizard(pool, link).await;
    }
    let intro = Reply::text(
        link.chat_id,
        link.locale.pick(
            "Choose a section to edit, or send /cancel to stop.",
            "بخشی را برای ویرایش انتخاب کنید یا برای توقف این دستور را بفرستید:\n/cancel",
        ),
    );
    let mut out = vec![intro];
    out.extend(super::registration::section_menu(pool, link, &reg, vec![]).await?);
    Ok(out)
}

/// The question message. `wizard` adds the «قبلی»/exit navigation row; `note` is an optional line shown above the
/// question; `skip_all` adds «همه را رد کن» on the first partner question. `rev` is the wizard revision token: when
/// set, every button carries it so a tap on an older question is refused.
#[allow(clippy::too_many_arguments)]
pub(super) fn ask_field_opts(
    chat_id: i64,
    loc: Locale,
    def: &FieldDef,
    selected: &[String],
    wizard: bool,
    note: Option<String>,
    skip_all: bool,
    rev: Option<&str>,
) -> Reply {
    let callback = |data: &str| match rev {
        Some(rev) => format!("edit:{rev}:{data}"),
        None => format!("edit:{data}"),
    };
    super::fields::ask_field_opts(chat_id, loc, def, selected, wizard, note, skip_all, &callback)
}

pub(super) fn state_str(st: &Json, key: &str) -> Option<String> {
    st.get(key).and_then(|v| v.as_str()).map(|s| s.to_string())
}

pub(super) fn state_list(st: &Json, key: &str) -> Vec<String> {
    st.get(key).and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

/// Keep the derived fields in step with their source after an answer. A matchmaker's own value outranks this.
pub(super) fn derive_after_save(profile: &mut Profile, key: &str) {
    match key {
        "date_of_birth" => {
            if let Some(Value::Text(dob)) = profile.get("date_of_birth").cloned() {
                if let Some(age) = matchmaking_core::age_from_date(&dob) {
                    profile.set("age", Value::Num(age as f64), Provenance::User);
                }
            }
        }
        "children" => {
            if let Some(Value::Records(rows)) = profile.get("children").cloned() {
                profile.set("children_count", Value::Num(rows.len() as f64), Provenance::User);
            }
        }
        "has_children" => {
            if matches!(profile.get("has_children"), Some(Value::Bool(false))) {
                profile.set("children_count", Value::Num(0.0), Provenance::User);
            }
        }
        "children_count" if matches!(profile.get("children_count"), Some(Value::Num(n)) if *n == 0.0) => {
            profile.set("has_children", Value::Bool(false), Provenance::User);
        }
        _ => {}
    }
}

/// Who supplied an edit: the candidate while their registration is collecting, otherwise the matchmaker.
async fn edit_actor(pool: &SqlitePool, chat_id: i64) -> Result<matchmaking_core::autonomy::Actor, String> {
    if super::registration::collecting(pool, chat_id).await.map_err(err)? {
        Ok(matchmaking_core::autonomy::Actor::Candidate)
    } else {
        Ok(matchmaking_core::autonomy::Actor::Matchmaker)
    }
}

/// What happened to an answer: it was stored, the matchmaker's value outranks it, or it failed validation.
pub(super) enum SaveOutcome {
    Saved,
    Refused(String),
    Invalid(String),
}

/// The same, recording who supplied the value: the matchmaker in the app, or the candidate in the bot.
pub(super) async fn save_answer_as(
    pool: &SqlitePool,
    link: &Link,
    reg: &FieldRegistry,
    key: &str,
    value: Value,
    actor: matchmaking_core::autonomy::Actor,
    raw: Option<String>,
) -> Result<SaveOutcome, String> {
    if let Err(e) = reg.validate_value_for(key, &value, link.locale) {
        return Ok(SaveOutcome::Invalid(e));
    }
    let mut p = load_profile(pool, &link.profile_id).await?;
    if !p.profile.set_with_raw(key, value, Provenance::User, raw) {
        return Ok(SaveOutcome::Refused(link
            .locale
            .pick(
                "Your matchmaker has already filled this in, so only they can change it. I kept it as it is.",
                "مشاورتان قبلاً این را پر کرده است، پس فقط او می‌تواند آن را تغییر دهد. آن را همان‌طور نگه داشتم.",
            )
            .to_string()));
    }
    derive_after_save(&mut p.profile, key);
    let label = reg.get(key).map(|def| def.label_for(link.locale)).unwrap_or(link.locale.pick("answer", "پاسخ"));
    MmRepository::update_profile_data(pool, &p.profile).await.map_err(|error| field_save_error(label, error))?;
    MmRepository::audit_as(pool, actor, "update", "profile", &link.profile_id, Some(key)).await;
    Ok(SaveOutcome::Saved)
}

/// Move to the next question, or finish.
async fn advance_edit(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, st: &Json, out: Vec<Reply>) -> R {
    super::registration::advance(pool, link, reg, st, out).await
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
            if text.trim() == render::exit_wizard_button(loc) {
                repo::clear_state(pool, chat_id).await.map_err(err)?;
                let mut out = vec![Reply::text(chat_id, render::wizard_paused_text(loc))];
                out.extend(super::home::open(pool, link, None).await?);
                return Ok(out);
            }
            let def = reg.get(&key).ok_or("field missing")?.clone();
            let Some(value) = parse_typed(&def, text) else {
                let message = if key == "date_of_birth" {
                    render::date_invalid_text(loc).to_string()
                } else if key == "phone" {
                    render::phone_invalid_text(loc).to_string()
                } else {
                    super::registration::invalid_answer(&def, loc)
                };
                return super::registration::reprompt_invalid(pool, link, &reg, &st, &def, message).await;
            };
            let actor = edit_actor(pool, chat_id).await?;
            match save_answer_as(pool, link, &reg, &key, value, actor, Some(text.to_string())).await? {
                SaveOutcome::Invalid(msg) => {
                    let message = format!("{} {}", render::esc(&msg), super::registration::invalid_answer(&def, loc));
                    super::registration::reprompt_invalid(pool, link, &reg, &st, &def, message).await
                }
                SaveOutcome::Refused(msg) => advance_edit(pool, link, &reg, &st, vec![Reply::text(chat_id, msg)]).await,
                SaveOutcome::Saved => advance_edit(pool, link, &reg, &st, vec![]).await,
            }
        }
        Some("pref") => pref_text(pool, link, st, text).await,
        Some("reply") => {
            let match_id = state_str(&st, "match_id");
            repo::add_inbound_message(pool, &link.profile_id, text, match_id.as_deref()).await.map_err(err)?;
            repo::clear_state(pool, chat_id).await.map_err(err)?;
            Ok(vec![Reply::text(chat_id, loc.pick("Thank you, I have passed that to your matchmaker.", "ممنون، این را به مشاورتان رساندم."))])
        }
        _ => {
            repo::clear_state(pool, chat_id).await.map_err(err)?;
            repo::add_inbound_message(pool, &link.profile_id, text, None).await.map_err(err)?;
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
        return Ok(vec![Reply::text(link.chat_id, loc.pick("Please wait for the question, or use /cancel.", "منتظر پرسش بمانید. برای لغو: /cancel"))]);
    }
    if status.as_deref() != Some("sent") || state["profile_id"] != link.profile_id || state["linked_at"] != link.linked_at {
        super::agent_message::clear_info(pool, outbox_id).await?;
        repo::add_inbound_message(pool, &link.profile_id, text, None).await.map_err(err)?;
        return Ok(vec![Reply::text(link.chat_id, loc.pick("That question is no longer active. Your message was passed to your matchmaker.", "این پرسش دیگر فعال نیست. پیام شما به مشاورتان فرستاده شد."))]);
    }
    let key = state["field"].as_str().ok_or("Request field missing")?;
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await.map_err(err)?;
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
            repo::add_inbound_on(&mut *transaction, &link.profile_id, text, None).await.map_err(err)?;
            transaction.commit().await.map_err(err)?;
            return Ok(vec![Reply::text(link.chat_id, loc.pick("That question is no longer needed. Your message was passed to your matchmaker.", "این پرسش دیگر لازم نیست. پیام شما به مشاورتان فرستاده شد."))]);
        }
    };
    let Some(value) = parse_typed(&definition, text).filter(|value| reg.validate_value_for(key, value, loc).is_ok()) else {
        transaction.rollback().await.map_err(err)?;
        return Ok(vec![Reply::text(link.chat_id, loc.pick("I could not read that answer. Please try again, or use /cancel.", "پاسخ خوانده نشد. دوباره پاسخ دهید یا برای لغو این دستور را بفرستید:\n/cancel"))]);
    };
    let payload = serde_json::to_value(value).map_err(err)?;
    let run_id = crate::ai::repo::insert_run(&mut *transaction, Some(&link.profile_id), None, "extract", "rules", "telegram", false, "", None, &json!({"ambiguous":[],"request_outbox_id":outbox_id})).await.map_err(err)?;
    crate::ai::repo::insert_suggestion(&mut *transaction, &link.profile_id, run_id, "field", key, &payload, text, 1.0, false, "telegram", "rule").await.map_err(err)?;
    repo::add_inbound_on(&mut *transaction, &link.profile_id, text, None).await.map_err(err)?;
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

pub(super) async fn preferences_page(pool: &SqlitePool, link: &Link, requested: usize) -> R {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let prefs = MmRepository::get_preferences(pool, &link.profile_id).await.map_err(err)?;
    let loc = link.locale;
    let mut text = format!("<b>{}</b>\n", loc.pick("What you are looking for", "آنچه به دنبالش هستید"));
    if prefs.is_empty() {
        text.push_str(loc.pick("Nothing set yet. Add a preference to tell your matchmaker what matters to you.\n", "هنوز ترجیحی ثبت نشده است. یک ترجیح اضافه کنید تا مشاورتان بداند چه چیزی برای شما مهم است.\n"));
    }
    let mut kb: Keyboard = vec![];
    let page = super::home::Page::new(requested, prefs.len());
    for (i, p) in prefs.iter().enumerate().filter(|(index, _)| page.range().contains(index)) {
        text.push_str(&format!("{}. {}\n", num(loc, i + 1), render::user_text(loc, &describe_preference_for(p, &reg, loc))));
        kb.push(vec![button(format!("{} {}", loc.pick("Remove", "حذف"), num(loc, i + 1)), format!("pref:del:{}", p.id))]);
    }
    kb.extend(page.controls("prefs", loc));
    kb.push(vec![button(loc.pick("Add preference", "افزودن ترجیح"), "pref:add")]);
    kb.push(super::home::navigation(loc, "home:profile"));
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
        return Ok(vec![preference_limit(link)]);
    }
    let described = describe_preference_for(&pref, &reg, loc);
    prefs.push(pref);
    MmRepository::save_preferences(pool, &link.profile_id, &prefs).await.map_err(|error| field_save_error(def.label_for(loc), error))?;
    MmRepository::audit(pool, "update_preferences", "profile", &link.profile_id, Some(&format!("{} items", prefs.len()))).await;
    repo::clear_state(pool, chat_id).await.map_err(err)?;
    Ok(vec![Reply::text(chat_id, format!("{} {}\n{}", loc.pick("Added:", "اضافه شد:"), render::user_text(loc, &described), loc.pick("Send /preferences to review.", "برای مرور ترجیح‌ها: /preferences")))])
}

fn preference_limit(link: &Link) -> Reply {
    let loc = link.locale;
    Reply::with_keyboard(link.chat_id, loc.pick("You have 100 preferences. Remove one to add another.", "۱۰۰ ترجیح دارید. برای افزودن ترجیح جدید، یکی را حذف کنید."),
        vec![vec![button(loc.pick("Manage preferences", "مدیریت ترجیح‌ها"), "home:prefs")]])
}

fn preference_number(link: &Link, state: &Json, text: impl Into<String>) -> Reply {
    let loc = link.locale;
    let step = state["step"].as_str().unwrap_or("lo");
    let rev = state["rev"].as_str().unwrap_or_default();
    Reply::with_keyboard(link.chat_id, text, vec![vec![
        button(loc.pick("Skip", "رد کردن"), format!("pref:skip:{step}:{rev}")),
        button(loc.pick("Cancel", "لغو"), format!("pref:cancel:{step}:{rev}")),
    ]])
}

async fn pref_text(pool: &SqlitePool, link: &Link, mut st: Json, text: &str) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    let step = state_str(&st, "step").unwrap_or_default();
    if step != "lo" && step != "hi" {
        return Ok(vec![Reply::text(chat_id, loc.pick("Please use the buttons, or send /cancel.", "از دکمه‌ها استفاده کنید. برای لغو: /cancel"))]);
    }
    let t = text.trim();
    let value = if is_skip_word(t) { Some(Json::Null) } else { parse_number(t).filter(|n| n.is_finite()).map(|n| json!(n)) };
    let Some(value) = value else {
        if st["rev"].is_null() {
            st["rev"] = json!(uuid::Uuid::new_v4().simple().to_string());
            repo::set_state(pool, chat_id, &st).await.map_err(err)?;
        }
        return Ok(vec![preference_number(link, &st, loc.pick("Enter a number, for example 30, or select Skip.", "یک عدد، مثلاً ۳۰، وارد کنید یا رد کردن را بزنید."))]);
    };
    st[&step] = value;
    if step == "lo" {
        st["step"] = json!("hi");
        st["rev"] = json!(uuid::Uuid::new_v4().simple().to_string());
        repo::set_state(pool, chat_id, &st).await.map_err(err)?;
        return Ok(vec![preference_number(link, &st, loc.pick("Enter the highest value you’d accept.", "بیشترین مقداری را که می‌پذیرید وارد کنید."))]);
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

pub(super) fn stale_reply(chat_id: i64, message_id: Option<i64>, id: &str, kind: render::StaleKind, loc: Locale) -> Vec<Reply> {
    let (popup, text, keyboard) = render::stale(kind, loc);
    vec![toast(id, popup), Reply::menu(chat_id, message_id, text, keyboard)]
}

pub(super) fn toast(id: &str, text: &str) -> Reply {
    Reply::AnswerCallback { id: id.to_string(), text: Some(text.to_string()) }
}

pub(super) fn done(id: &str) -> Reply {
    Reply::AnswerCallback { id: id.to_string(), text: None }
}

fn confirm_introduction(link: &Link, cb_id: &str, message_id: Option<i64>, id: &str, confirmation: super::callback::Confirmation<'_>, ending: bool) -> Vec<Reply> {
    let loc = link.locale;
    let (title, label) = if ending {
        (loc.pick("End this introduction?", "این معرفی پایان یابد؟"), loc.pick("End introduction", "پایان معرفی"))
    } else {
        (loc.pick("Decline this introduction?", "این معرفی رد شود؟"), loc.pick("Decline introduction", "رد معرفی"))
    };
    let body = loc.pick("Nothing more will be shared. You can’t undo this.", "اطلاعات بیشتری به اشتراک گذاشته نمی‌شود. این کار قابل بازگشت نیست.");
    vec![done(cb_id), Reply::menu(link.chat_id, message_id, format!("<b>{title}</b>\n{body}"), vec![vec![
        super::types::danger(label, confirmation.encode()),
        button(loc.pick("Keep introduction", "حفظ معرفی"), format!("match:open:{id}")),
    ]])]
}

async fn handle_callback(pool: &SqlitePool, cb: CallbackQuery, store: Option<&crate::mm::photo_repo::PhotoStore>) -> Result<Vec<Reply>, super::user_error::UserError> {
    use super::{callback::{Callback, Confirmation}, user_error::UserError};
    let (chat_id, message_id) = match &cb.message {
        Some(m) => (m.chat.id, Some(m.message_id)),
        None => (cb.from.id, None),
    };
    if cb.message.as_ref().map_or(false, |m| m.chat.kind != "private") || cb.from.is_bot || cb.from.id != chat_id {
        return Ok(vec![done(&cb.id)]);
    }
    let link = repo::link_by_chat(pool, chat_id).await.map_err(err)?;
    let guessed = match &link {
        Some(link) => link.locale,
        None => super::registration::onboarding_locale(pool, chat_id, cb.from.language_code.as_deref()).await?,
    };
    let stale = |kind| stale_reply(chat_id, message_id, &cb.id, kind, guessed);
    if link.is_some() && super::registration::is_blocked(pool, chat_id).await? {
        return Ok(vec![done(&cb.id), Reply::remove_keyboard(chat_id, guessed.pick("This bot is unavailable for this chat.", "این ربات برای این گفتگو در دسترس نیست."))]);
    }
    let Some(action) = cb.data.as_deref().and_then(Callback::parse) else {
        return Ok(stale(if link.is_some() { render::StaleKind::Button } else { render::StaleKind::Unlinked }));
    };
    let Some(link) = link else {
        let choice = match action {
            Callback::Language(chosen) => Some(chosen),
            Callback::Registration(rest) => rest.strip_prefix("lang:").and_then(Locale::parse),
            _ => None,
        };
        if let Some(chosen) = choice {
            if super::registration::choose_onboarding_locale(pool, chat_id, chosen).await? {
                let mut replies = vec![done(&cb.id)];
                replies.extend(super::registration::onboarding_prompt(pool, chat_id).await?);
                return Ok(replies);
            }
        }
        if let Callback::Registration(action) = action {
            if !super::registration::is_blocked(pool, chat_id).await? {
                return Ok(super::registration::onboarding_callback(pool, chat_id, cb.from.username.as_deref(), &cb.id, action, message_id, guessed).await?);
            }
        }
        return Ok(stale(render::StaleKind::Unlinked));
    };
    let loc = link.locale;
    let mut confirmation = None;
    let clear = |kb: Option<Keyboard>| message_id.map(|mid| Reply::EditMarkup { chat_id, message_id: mid, keyboard: kb });
    let mut out: Vec<Reply> = vec![];

    // Self-service registration buttons are pressed before consent exists, so they run before the consent gate.
    if let Callback::Registration(rest) = action {
        if let Some(state) = repo::get_state(pool, chat_id).await.map_err(err)?.filter(|state| state["flow"] == "template_ai") {
            return Ok(vec![done(&cb.id), Reply::text(chat_id, template_wait(pool, &link, &state).await?)]);
        }
        return Ok(super::registration::callback(pool, &link, &cb.id, rest, message_id).await?);
    }

    if let Callback::Language(chosen) = action {
        repo::set_language(pool, &link.profile_id, chosen).await.map_err(err)?;
        // A registration in progress stays in charge: resume it in the newly chosen language, never the generic
        // consent notice.
        if !link.consented && super::registration::active(pool, chat_id).await.map_err(err)? {
            let fresh = Link { locale: chosen, ..link.clone() };
            let mut out = vec![done(&cb.id)];
            out.extend(super::registration::resume(pool, &fresh).await?);
            return Ok(out);
        }
        out.push(done(&cb.id));
        out.push(Reply::text(chat_id, render::language_changed_text(chosen)));
        if link.consented {
            out.push(super::home::settings(&Link { locale: chosen, ..link.clone() }, message_id));
        } else {
            out.extend(clear(None));
            out.push(consent_prompt(chat_id, chosen));
        }
        return Ok(out);
    }

    if let Callback::Consent(rest) = action {
        // The generic notice must never move a self-registration's consent: that is the wizard's own button.
        if super::registration::active(pool, chat_id).await.map_err(err)? {
            return Ok(stale(render::StaleKind::Question));
        }
        if link.consented {
            return Ok(stale(render::StaleKind::Button));
        }
        out.push(done(&cb.id));
        out.extend(clear(None));
        if rest == "y" {
            repo::set_consent(pool, &link.profile_id).await.map_err(err)?;
            MmRepository::audit(pool, "telegram_consent", "profile", &link.profile_id, Some(&format!("v{}", repo::CONSENT_VERSION))).await;
            crate::mm::invite::release(pool, &link.profile_id).await.map_err(err)?;
            let p = load_profile(pool, &link.profile_id).await?;
            let reg = MmRepository::registry(pool).await.map_err(err)?;
            let ctx = completion_ctx(pool, &link.profile_id).await?;
            let report = p.profile.completion_report(&reg, &ctx);
            match render::claim_review_text(loc, &p.profile, &reg, &report) {
                Some(text) => out.push(Reply::with_keyboard(
                    chat_id,
                    text,
                    vec![vec![
                        button(render::claim_review_button(loc), "claim:ok"),
                        button(render::claim_edit_button(loc), "claim:edit"),
                    ]],
                )),
                None => out.push(Reply::text(chat_id, render::welcome_text(loc, &greeting_name(&p.profile, loc)))),
            }
        } else {
            repo::delete_link(pool, &link.profile_id).await.map_err(err)?;
            out.push(Reply::remove_keyboard(chat_id, render::consent_declined_text(loc)));
        }
        return Ok(out);
    }
    if !link.consented {
        let mut replies = vec![done(&cb.id)];
        replies.extend(unconsented(pool, &link, loc).await?);
        return Ok(replies);
    }

    let confirmed_data;
    let action = match action {
        Callback::Confirm(check) => {
            let (id, answer) = match check {
                Confirmation::Decline { id, status } => {
                    confirmation = Some((check, status));
                    (id, "n")
                }
                Confirmation::End { id, status } => {
                    confirmation = Some((check, status));
                    (id, "done")
                }
                Confirmation::Stop { id, status } => {
                    confirmation = Some((check, status));
                    (id, "no")
                }
                Confirmation::Photo { id, .. } | Confirmation::Preference { id, .. } => {
                    if !check.is_current(id, None) {
                        return Ok(stale(render::StaleKind::Button));
                    }
                    (id, "del")
                }
            };
            confirmed_data = format!("{answer}:{id}");
            match check {
                Confirmation::Decline { .. } => Callback::Intro(&confirmed_data),
                Confirmation::End { .. } | Confirmation::Stop { .. } => Callback::Outcome(&confirmed_data),
                Confirmation::Photo { .. } => Callback::Photo(&confirmed_data),
                Confirmation::Preference { .. } => Callback::Preference(&confirmed_data),
            }
        }
        action => action,
    };
    let expected = confirmation.map(|(_, status)| status);
    match action {
        Callback::Chat(rest) => {
            if let Some(legacy) = repo::get_state(pool, chat_id).await.map_err(err)?.filter(|state| state["flow"] == "match_chat") {
                super::chat_targets::migrate(pool, &link, &legacy).await?;
            }
            let mut out = vec![done(&cb.id)];
            out.extend(super::chat_targets::switch(pool, &link, rest).await?);
            Ok(out)
        }
        Callback::Intro(rest) => {
            let Some((answer, match_id)) = rest.split_once(':') else { return Ok(stale(render::StaleKind::Button)) };
            let Some(m) = MatchRepo::get(pool, match_id).await.map_err(err)? else { return Ok(stale(render::StaleKind::Introduction)) };
            if m.profile_a != link.profile_id && m.profile_b != link.profile_id {
                // Someone pressed a button for a match that is not theirs: refuse without saying anything about it.
                return Ok(stale(render::StaleKind::Button));
            }
            if confirmation.is_some_and(|(check, _)| !check.is_current(&m.id, Some(m.status))) {
                return Ok(stale(render::StaleKind::Introduction));
            }
            if crate::mm::match_commands::require_opposite_gender(pool, &m.profile_a, &m.profile_b, loc).await.is_err() {
                return Ok(stale(render::StaleKind::Introduction));
            }
            let (side, mine, other) = my_side(&m, &link.profile_id);
            if !matchmaking_core::can_record_responses(m.status) {
                return Ok(stale(render::StaleKind::Introduction));
            }
            let response = match answer {
                "y" => Interest::Interested,
                "n" => Interest::NotInterested,
                _ => return Ok(stale(render::StaleKind::Button)),
            };
            if mine == response {
                return Ok(stale(render::StaleKind::Introduction));
            }
            if answer == "n" && confirmation.is_none() {
                return Ok(confirm_introduction(&link, &cb.id, message_id, &m.id, Confirmation::Decline { id: &m.id, status: m.status }, false));
            }
            let (_, new_status) = crate::mm::match_commands::set_response_if_current(pool, &m.id, side, response, loc, expected)
                .await.map_err(|error| UserError::introduction(&m.id, error))?;
            out.push(done(&cb.id));
            out.extend(clear(None));
            match (response, new_status) {
                // both-interested and declined notices come from the notification layer, to avoid saying things twice
                (Interest::Interested, MatchStatus::BothInterested | MatchStatus::ContactExchanged) => {}
                (Interest::NotInterested, _) => out.push(Reply::text(chat_id, loc.pick("Understood, thank you. I have noted that you are not interested. Nothing more will be shared.", "متوجه شدم، ممنون. ثبت کردم که علاقه‌ای ندارید. چیز دیگری به اشتراک گذاشته نمی‌شود."))),
                (Interest::Interested, _) => {
                    let name = other_name(pool, &other, link.locale).await.map_err(|error| UserError::introduction(&m.id, error))?;
                    out.push(Reply::text(chat_id, match loc {
                        Locale::En => format!("Thank you! I will let you know when {} has answered.", render::esc(&name)),
                        Locale::Fa => format!("ممنون! وقتی {} پاسخ داد به شما خبر می‌دهم.", render::user_text(loc, &name)),
                    }));
                }
                _ => {}
            }
            Ok(out)
        }
        Callback::MatchOpen(match_id) => {
            let ms = visible_matches(pool, &link.profile_id).await?;
            match ms.iter().find(|m| m.id == match_id) {
                Some(m) => {
                    out.push(done(&cb.id));
                    out.extend(super::home::menu_from(open_match(pool, &link, m).await?, &link, message_id));
                    Ok(out)
                }
                None => {
                    let terminal = MatchRepo::get(pool, match_id).await.map_err(err)?.filter(|m|
                        (m.profile_a == link.profile_id || m.profile_b == link.profile_id)
                            && matches!(m.status, MatchStatus::Declined | MatchStatus::Stopped | MatchStatus::Closed));
                    match terminal {
                        Some(m) => Ok(vec![done(&cb.id), Reply::menu(chat_id, message_id, render::closed_introduction_status(loc, m.status), vec![super::home::navigation(loc, "home:matches")])]),
                        None => Ok(stale(render::StaleKind::Introduction)),
                    }
                },
            }
        }
        Callback::Outcome(rest) => {
            let Some((code, match_id)) = rest.split_once(':') else { return Ok(stale(render::StaleKind::Button)) };
            let Some(m) = MatchRepo::get(pool, match_id).await.map_err(err)? else { return Ok(stale(render::StaleKind::Introduction)) };
            if m.profile_a != link.profile_id && m.profile_b != link.profile_id {
                return Ok(stale(render::StaleKind::Button));
            }
            if confirmation.is_some_and(|(check, _)| !check.is_current(&m.id, Some(m.status))) {
                return Ok(stale(render::StaleKind::Introduction));
            }
            if code == "no" && m.status == MatchStatus::BothInterested {
                if confirmation.is_none() {
                    return Ok(confirm_introduction(&link, &cb.id, message_id, &m.id, Confirmation::Stop { id: &m.id, status: m.status }, false));
                }
                let (side, _, _) = my_side(&m, &link.profile_id);
                crate::mm::match_commands::set_response_if_current(pool, &m.id, side, Interest::NotInterested, loc, expected)
                    .await.map_err(|error| UserError::introduction(&m.id, error))?;
                return Ok(vec![done(&cb.id), Reply::text(chat_id, render::not_going_ahead_text(loc))]);
            }
            let to = match code {
                "met" => MatchStatus::Meeting,
                "talking" => MatchStatus::Conversation,
                "done" => MatchStatus::Feedback,
                "no" => {
                    if matches!(m.status, MatchStatus::IntroductionProposed | MatchStatus::BothInterested) {
                        MatchStatus::Declined
                    } else {
                        MatchStatus::Stopped
                    }
                }
                _ => return Ok(stale(render::StaleKind::Button)),
            };
            let ctx = TransitionContext { current: m.status, eligible: true, a: m.a_response, b: m.b_response, outcome: m.outcome };
            let req = TransitionRequest { reason: None, override_reason: None, outcome: None };
            match matchmaking_core::validate_transition_by_for(matchmaking_core::autonomy::Actor::Candidate, &ctx, to, &req, loc) {
                Err(_) => Ok(stale(render::StaleKind::Introduction)),
                Ok(_) => {
                    if confirmation.is_none() && matches!(code, "no" | "done") {
                        let check = if code == "done" { Confirmation::End { id: &m.id, status: m.status } }
                            else { Confirmation::Stop { id: &m.id, status: m.status } };
                        return Ok(confirm_introduction(&link, &cb.id, message_id, &m.id, check, code == "done"));
                    }
                    let receipt = loc.pick("Introduction update saved for your matchmaker.", "وضعیت معرفی برای مشاورتان ثبت شد.");
                    if matches!(code, "met" | "talking") && to.allowed_next().contains(&m.status) {
                        crate::mm::match_commands::check_transition_as(pool, matchmaking_core::autonomy::Actor::Candidate, &m.id, to, &req, loc)
                            .await.map_err(|error| UserError::introduction(&m.id, error))?;
                        let token = super::flow_undo::record_reversible_outcome(pool, &link, &m.id, m.status, to)
                            .await.map_err(|error| UserError::introduction(&m.id, error))?;
                        MmRepository::audit_as(pool, matchmaking_core::autonomy::Actor::Candidate, "match_transition", "match", &m.id,
                            Some(&format!("{} -> {}", m.status.as_str(), to.as_str()))).await;
                        notify::after_status_change(pool, &m.id, m.status, to).await;
                        return Ok(vec![done(&cb.id), super::flow_undo::receipt(&link, receipt, &token)]);
                    }
                    crate::mm::match_commands::transition_match_if_current(
                        pool,
                        matchmaking_core::autonomy::Actor::Candidate,
                        &m.id,
                        to,
                        None,
                        None,
                        None,
                        loc,
                        expected,
                    )
                    .await.map_err(|error| UserError::introduction(&m.id, error))?;
                    out.push(done(&cb.id));
                    out.push(Reply::text(
                        chat_id,
                        receipt,
                    ));
                    Ok(out)
                }
            }
        }
        Callback::Settings(rest) => match rest {
            "n:on" | "n:off" => {
                repo::set_notifications(pool, &link.profile_id, rest == "n:on").await.map_err(err)?;
                out.push(toast(&cb.id, if rest == "n:on" { loc.pick("Notifications on", "اعلان‌ها روشن شد") } else { loc.pick("Notifications off", "اعلان‌ها خاموش شد") }));
                let refreshed = Link { notifications_enabled: rest == "n:on", ..link.clone() };
                out.push(super::home::settings(&refreshed, message_id));
                Ok(out)
            }
            "lang" | "unlink" | "forget" => Ok(vec![done(&cb.id), super::home::settings_detail(&link, message_id, rest)]),
            _ => Ok(stale(render::StaleKind::Button)),
        },
        Callback::Unlink(rest) => {
            out.push(done(&cb.id));
            out.extend(clear(None));
            if rest == "y" {
                repo::delete_link(pool, &link.profile_id).await.map_err(err)?;
                MmRepository::audit(pool, "telegram_unlink", "profile", &link.profile_id, None).await;
                out.push(Reply::remove_keyboard(chat_id, loc.pick("This chat is disconnected. Your matchmaker can send a new invitation if you want to reconnect.", "انجام شد. این گفتگو دیگر وصل نیست. اگر خواستید دوباره وصل شوید، مشاورتان می‌تواند دعوت‌نامه جدیدی بفرستد.")));
            } else {
                out.push(super::home::settings(&link, message_id));
            }
            Ok(out)
        }
        Callback::Forget(rest) => {
            out.push(done(&cb.id));
            out.extend(clear(None));
            if rest == "y" {
                let created = repo::add_request(pool, &link.profile_id, "deletion").await.map_err(err)?;
                if created {
                    MmRepository::audit(pool, "data_deletion_requested", "profile", &link.profile_id, None).await;
                }
                out.push(Reply::text(chat_id, loc.pick("Data deletion requested. Your matchmaker will let you know when your data has been deleted.", "درخواست حذف داده‌ها برای مشاورتان ارسال شد. پس از حذف داده‌ها، مشاورتان به شما خبر می‌دهد.")));
            } else {
                out.push(super::home::settings(&link, message_id));
            }
            Ok(out)
        }
        Callback::Claim(rest) => match rest {
            "ok" => {
                // Confirming a claim review records that the person checked it; provenance stays AI/rule so the
                // values remain undoable, and nothing the person did not edit becomes theirs.
                MmRepository::audit_as(pool, matchmaking_core::autonomy::Actor::Candidate, "claim_reviewed", "profile", &link.profile_id, None).await;
                out.push(done(&cb.id));
                out.extend(clear(None));
                out.push(Reply::text(chat_id, render::claim_confirmed_text(loc)));
                Ok(out)
            }
            "edit" => {
                let reg = MmRepository::registry(pool).await.map_err(err)?;
                out.push(done(&cb.id));
                out.extend(clear(None));
                out.extend(super::registration::section_menu(pool, &link, &reg, vec![]).await?);
                Ok(out)
            }
            _ => Ok(stale(render::StaleKind::Button)),
        },
        Callback::Page { list, page } => {
            out.push(done(&cb.id));
            out.extend(super::home::list(pool, &link, list, page, message_id).await?);
            Ok(out)
        }
        Callback::Home(rest) => Ok(super::home::callback(pool, &link, &cb.id, rest, message_id, store).await?),
        Callback::Photo(rest) => Ok(super::home::photo_callback(pool, &link, &cb.id, rest, message_id, store).await?),
        Callback::Undo(token) => {
            let Some(list) = super::flow_undo::restore(pool, &link, token).await? else { return Ok(stale(render::StaleKind::Button)) };
            let (label, target) = if list == "photos" {
                (loc.pick("Photo restored.", "عکس بازگردانده شد."), "home:photos")
            } else if list == "matches" {
                (loc.pick("Introduction update undone.", "به‌روزرسانی معرفی بازگردانده شد."), "home:matches")
            } else {
                (loc.pick("Preference restored.", "ترجیح بازگردانده شد."), "home:prefs")
            };
            Ok(vec![done(&cb.id), Reply::menu(chat_id, message_id, label, vec![super::home::navigation(loc, target)])])
        }
        Callback::Questionnaire(rest) => Ok(questionnaire_callback(pool, &link, &cb.id, rest, message_id).await?),
        Callback::Edit(rest) => Ok(super::home::with_navigation(with_message_id(edit_callback(pool, &link, &cb.id, rest, out, message_id).await?, chat_id, message_id), &link, "home:edit")),
        Callback::Preference(rest) => Ok(super::home::with_navigation(with_message_id(pref_callback(pool, &link, &cb.id, rest, out, message_id).await?, chat_id, message_id), &link, "home:prefs")),
        _ => Ok(stale(render::StaleKind::Button)),
    }
}

async fn edit_callback(pool: &SqlitePool, link: &Link, cb_id: &str, rest: &str, mut out: Vec<Reply>, message_id: Option<i64>) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    // Wizard buttons carry a revision token: a tap from an earlier question is refused without moving the wizard.
    let (rev, rest) = match rest.split_once(':') {
        Some((token, tail)) if token.len() == 32 && token.chars().all(|c| c.is_ascii_hexdigit()) => (Some(token), tail),
        _ => (None, rest),
    };
    if let Some(rev) = rev {
        let current = repo::get_state(pool, chat_id).await.map_err(err)?;
        if current.as_ref().and_then(|st| state_str(st, "rev")).as_deref() != Some(rev) {
            return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Question, loc));
        }
    }
    // A wizard answer removes the keyboard from the message that was tapped; `with_message_id` fills the id.
    if rev.is_some() {
        out.push(Reply::EditMarkup { chat_id, message_id: 0, keyboard: None });
    }
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    out.push(done(cb_id));

    if repo::get_state(pool, chat_id).await.map_err(err)?.is_some_and(|state| state["paused"] == true) {
        return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Question, loc));
    }

    if rest == "exit" {
        let Some(state) = repo::get_state(pool, chat_id).await.map_err(err)? else {
            return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Question, loc));
        };
        super::registration::pause_wizard(pool, chat_id, state).await?;
        out.push(Reply::text(chat_id, render::wizard_paused_text(loc)));
        out.extend(super::home::open(pool, link, None).await?);
        return Ok(out);
    }

    // "edit:f:<key>" starts a single-field edit from the menu
    if let Some(key) = rest.strip_prefix("f:") {
        let Some(def) = reg.get(key).filter(|d| editable(d)) else { return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Question, loc)) };
        if matches!(def.kind, FieldKind::Records(_)) {
            let mut out = vec![done(cb_id)];
            out.extend(start_child_editor(pool, link, &reg, "edit", vec![key.to_string()]).await?);
            return Ok(out);
        }
        let rev = uuid::Uuid::new_v4().simple().to_string();
        let section = super::registration::section_of(key);
        let mut sections = vec![Vec::<&str>::new(); section + 1];
        sections[section].push(key);
        let state = json!({"flow": "edit", "queue": [key], "current": key, "multi": [], "rev": rev, "section": section, "sections": sections});
        repo::set_state(pool, chat_id, &state).await.map_err(err)?;
        let header = format!("{} · {} {} {} {}", render::esc(render::section_title(loc, section)), loc.pick("Question", "پرسش"), num(loc, 1), loc.pick("of", "از"), num(loc, 1));
        out.push(ask_field_opts(chat_id, loc, def, &[], true, Some(header), false, Some(&rev)));
        return Ok(out);
    }
    if let Some(index) = rest.strip_prefix("sec:") {
        let Some(st) = repo::get_state(pool, chat_id).await.map_err(err)? else {
            return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Question, loc));
        };
        let Ok(index) = index.parse::<usize>() else { return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Question, loc)) };
        return super::registration::open_section(pool, link, &reg, &st, index, out).await;
    }
    if rest == "finish" {
        let Some(st) = repo::get_state(pool, chat_id).await.map_err(err)? else {
            return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Question, loc));
        };
        if st["step"] != "review" || st["paused"] == true {
            return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Question, loc));
        }
        return super::registration::confirm(pool, link, &st, out).await;
    }
    if rest == "sections" {
        let Some(st) = repo::get_state(pool, chat_id).await.map_err(err)?.filter(|st| st["step"] == "review" && st["paused"] != true) else {
            return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Question, loc));
        };
        return super::registration::review_sections(pool, link, st, out).await;
    }
    if rest == "back" || rest == "next" || rest == "skipsec" {
        let Some(st) = repo::get_state(pool, chat_id).await.map_err(err)? else {
            return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Question, loc));
        };
        if rest == "back" && st.get("child").is_some() {
            let mut state = st.clone();
            let sub = st["child"]["sub"].as_u64().unwrap_or(0);
            let row = st["child"]["row"].as_u64().unwrap_or(0);
            if sub == 0 && row == 0 {
                return super::registration::back(pool, link, &reg, &st, out).await;
            }
            if sub > 0 {
                state["child"]["sub"] = json!(sub - 1);
            } else if let Some(FieldKind::Records(fields)) = reg.get("children").map(|def| &def.kind) {
                state["child"]["row"] = json!(row - 1);
                state["child"]["sub"] = json!(fields.len().saturating_sub(1));
            }
            state["rev"] = json!(uuid::Uuid::new_v4().simple().to_string());
            repo::set_state(pool, chat_id, &state).await.map_err(err)?;
            out.extend(resume_child_editor(link, &reg, &state));
            return Ok(out);
        }
        return match rest {
            "back" if st["step"] == "review_sections" => super::registration::return_to_review(pool, link, &reg, &st, out).await,
            "back" => super::registration::back(pool, link, &reg, &st, out).await,
            "skipsec" => super::registration::skip_section(pool, link, &reg, &st, out).await,
            _ => super::registration::advance(pool, link, &reg, &st, out).await,
        };
    }
    // The same button handling serves the profile editor and the self-service registration wizard.
    let Some(st) = repo::get_state(pool, chat_id).await.map_err(err)?.filter(|s| matches!(state_str(s, "flow").as_deref(), Some("edit") | Some("register"))) else {
        return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Question, loc));
    };
    let registering = state_str(&st, "flow").as_deref() == Some("register");
    if st.get("child").is_some() {
        if rest == "skip" {
            return super::registration::advance(pool, link, &reg, &st, out).await;
        }
        return child_callback(pool, link, cb_id, rest, st, out).await;
    }
    let Some(key) = state_str(&st, "current") else { return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Question, loc)) };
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
            let Some(opt) = i.parse::<usize>().ok().and_then(|i| opts.get(i)).cloned() else { return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Question, loc)) };
            let mut sel = state_list(&st, "multi");
            if let Some(pos) = sel.iter().position(|s| *s == opt) { sel.remove(pos); } else { sel.push(opt); }
            let mut st2 = st.clone();
            st2["multi"] = json!(sel);
            repo::set_state(pool, chat_id, &st2).await.map_err(err)?;
            out.pop();
            out.push(done(cb_id));
            if let Reply::Send { keyboard, .. } = ask_field_opts(chat_id, loc, &def, &sel, true, None, false, rev) {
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
    let Some(value) = value else { return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Question, loc)) };
    let actor = edit_actor(pool, chat_id).await?;
    let shown = matchmaking_core::display_value_in(&reg, &key, &value, loc).unwrap_or_default();
    match save_answer_as(pool, link, &reg, &key, value, actor, Some(shown.clone())).await? {
        SaveOutcome::Invalid(msg) => {
            out.push(Reply::text(chat_id, format!("{} {}", loc.pick("That does not look right:", "این درست به نظر نمی‌رسد:"), render::esc(&msg))));
            Ok(out)
        }
        SaveOutcome::Refused(msg) => {
            out.push(Reply::text(chat_id, msg));
            if registering {
                super::registration::advance(pool, link, &reg, &st, out).await
            } else {
                advance_edit(pool, link, &reg, &st, out).await
            }
        }
        SaveOutcome::Saved => {
            if registering {
                super::registration::advance(pool, link, &reg, &st, out).await
            } else {
                advance_edit(pool, link, &reg, &st, out).await
            }
        }
    }
}

async fn pref_callback(pool: &SqlitePool, link: &Link, cb_id: &str, rest: &str, mut out: Vec<Reply>, message_id: Option<i64>) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    let done_label = loc.pick("Save choices", "ذخیره گزینه‌ها");
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    out.push(done(cb_id));

    if rest == "add" {
        if MmRepository::get_preferences(pool, &link.profile_id).await.map_err(err)?.len() >= MAX_PREFERENCES {
            out.push(preference_limit(link));
            return Ok(out);
        }
        let buttons: Vec<InlineButton> = pref_fields(&reg).into_iter().map(|d| button(d.label_for(loc).to_string(), format!("pref:f:{}", d.key))).collect();
        repo::set_state(pool, chat_id, &json!({"flow": "pref", "step": "field"})).await.map_err(err)?;
        out.push(Reply::with_keyboard(chat_id, loc.pick("What is it about?", "درباره چیست؟"), rows(buttons, 2)));
        return Ok(out);
    }
    if let Some(id) = rest.strip_prefix("del:") {
        let Some((token, index)) = super::flow_undo::remove_preference(pool, link, id).await? else {
            return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Preference, loc));
        };
        MmRepository::audit_as(pool, matchmaking_core::autonomy::Actor::Candidate, "update_preferences", "profile", &link.profile_id, None).await;
        out.extend(super::home::list(pool, link, "prefs", index / 8, message_id).await?);
        out.push(super::flow_undo::receipt(link, loc.pick("Preference removed.", "ترجیح حذف شد."), &token));
        return Ok(out);
    }
    let Some(mut st) = repo::get_state(pool, chat_id).await.map_err(err)?.filter(|s| state_str(s, "flow").as_deref() == Some("pref")) else {
        return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Preference, loc));
    };

    if let Some((action @ ("skip" | "cancel"), version)) = rest.split_once(':') {
        let Some((step, rev)) = version.split_once(':') else { return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Preference, loc)) };
        if st["step"] != step || st["rev"] != rev { return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Preference, loc)); }
        if action == "cancel" {
            repo::clear_state(pool, chat_id).await.map_err(err)?;
            out.extend(super::home::list(pool, link, "prefs", 0, message_id).await?);
        } else {
            out.extend(super::home::menu_from(pref_text(pool, link, st, "skip").await?, link, message_id));
        }
        return Ok(out);
    }

    if let Some(key) = rest.strip_prefix("f:") {
        if st["step"] != "field" { return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Preference, loc)); }
        let Some(def) = pref_fields(&reg).into_iter().find(|d| d.key == key).cloned() else { return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Preference, loc)) };
        st = json!({"flow": "pref", "step": "value", "field": key, "values": []});
        match &def.kind {
            FieldKind::Choice(opts) | FieldKind::MultiChoice(opts) => {
                repo::set_state(pool, chat_id, &st).await.map_err(err)?;
                let mut kb = rows(opts.iter().enumerate().map(|(i, o)| button(option_label(&def, o, loc), format!("pref:m:{i}"))).collect(), 2);
                kb.push(vec![button(done_label, "pref:done")]);
                out.push(Reply::with_keyboard(chat_id, format!("<b>{}</b>\n{}", render::esc(def.label_for(loc)), loc.pick("Select all that apply, then choose Save choices.", "همه گزینه‌های مرتبط را انتخاب کنید، سپس «ذخیره گزینه‌ها» را بزنید.")), kb));
            }
            FieldKind::Bool => {
                repo::set_state(pool, chat_id, &st).await.map_err(err)?;
                out.push(Reply::with_keyboard(chat_id, format!("<b>{}</b>", render::esc(def.label_for(loc))), vec![vec![button(loc.pick("Yes", "بله"), "pref:b:1"), button(loc.pick("No", "خیر"), "pref:b:0")]]));
            }
            _ => {
                st["step"] = json!("lo");
                st["rev"] = json!(uuid::Uuid::new_v4().simple().to_string());
                repo::set_state(pool, chat_id, &st).await.map_err(err)?;
                out.push(preference_number(link, &st, format!("<b>{}</b>\n{}", render::esc(def.label_for(loc)), loc.pick("Enter the lowest value you’d accept.", "کمترین مقداری را که می‌پذیرید وارد کنید."))));
            }
        }
        return Ok(out);
    }
    let field = state_str(&st, "field").unwrap_or_default();
    let Some(def) = reg.get(&field).cloned() else { return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Preference, loc)) };

    if let Some(i) = rest.strip_prefix("m:") {
        let (FieldKind::Choice(opts) | FieldKind::MultiChoice(opts)) = &def.kind else { return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Preference, loc) ) };
        let Some(opt) = i.parse::<usize>().ok().and_then(|i| opts.get(i)).cloned() else { return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Preference, loc)) };
        let mut vals = state_list(&st, "values");
        if let Some(pos) = vals.iter().position(|s| *s == opt) { vals.remove(pos); } else { vals.push(opt); }
        st["values"] = json!(vals);
        repo::set_state(pool, chat_id, &st).await.map_err(err)?;
        let mut kb = rows(opts.iter().enumerate().map(|(i, o)| button(format!("{}{}", if vals.contains(o) { "✓ " } else { "" }, option_label(&def, o, loc)), format!("pref:m:{i}"))).collect(), 2);
        kb.push(vec![button(done_label, "pref:done")]);
        kb.push(super::home::navigation(loc, "home:prefs"));
        out.push(Reply::EditMarkup { chat_id, message_id: 0, keyboard: Some(kb) }); // caller fills in the message id
        return Ok(out);
    }
    if rest == "done" {
        if state_list(&st, "values").is_empty() {
            return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Preference, loc));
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
            return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Preference, loc));
        }
        let strength = match s {
            "required" => Strength::Required,
            "deal_breaker" => Strength::DealBreaker,
            "preferred" => Strength::Preferred,
            "flexible" => Strength::Flexible,
            _ => return Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Preference, loc)),
        };
        out.extend(finish_preference(pool, link, &st, strength).await?);
        return Ok(out);
    }
    Ok(stale_reply(chat_id, message_id, cb_id, render::StaleKind::Preference, loc))
}
