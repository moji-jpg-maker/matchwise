//! Self-service candidate intake (M13 phase 3).
//!
//! A chat without an invitation can register itself when the operator has opened registration. The wizard lives in
//! the same `mm_telegram_state` row the profile editor uses, so a restart resumes it, and every step is deterministic
//! (no model calls). Until the wizard finishes, the profile is a `draft`: every matching and scheduling path filters
//! on `status = 'active'`, so a half-finished profile can never be scored or introduced.
//!
//! Abuse is bounded per chat (messages per minute), per organization (new chats per hour) and per day, and a chat can
//! be blocked outright. An unfinished registration is reminded twice and archived after a week.

use super::engine::{ask_field, completion_ctx, editable_queue, maybe_start_children, parse_typed, save_answer_as, state_list, state_str};
use super::render;
use super::repo::{self, Link};
use super::types::{button, Reply};
use crate::mm::repository::MmRepository;
use chrono::{DateTime, Duration, Utc};
use matchmaking_core::{Actor, FieldRegistry, Locale, Profile};
use rand::RngCore;
use serde_json::{json, Value as Json};
use sqlx::{Row, SqlitePool};

type R = Result<Vec<Reply>, String>;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

pub const MESSAGES_PER_MINUTE: i64 = 20;
pub const NEW_CHATS_PER_HOUR: i64 = 20;
pub const DEFAULT_REGISTRATIONS_PER_DAY: i64 = 50;
const FIRST_REMINDER_HOURS: i64 = 24;
const SECOND_REMINDER_AFTER_HOURS: i64 = 48;
const ARCHIVE_AFTER_DAYS: i64 = 7;

const ACTIVE_STATES: [&str; 4] = ["awaiting_language", "awaiting_challenge", "awaiting_consent", "collecting"];

// ------------------------------------------------------------------ settings

/// Open registration is off unless the operator turned it on (the config file, written by `provision`/boot).
pub async fn enabled(pool: &SqlitePool) -> Result<bool, String> {
    Ok(repo::get_meta(pool, "telegram_open_registration").await.map_err(err)?.map_or(false, |v| v == "1"))
}

async fn per_day(pool: &SqlitePool) -> Result<i64, String> {
    Ok(repo::get_meta(pool, "telegram_registrations_per_day")
        .await
        .map_err(err)?
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_REGISTRATIONS_PER_DAY))
}

pub async fn is_blocked(pool: &SqlitePool, chat_id: i64) -> Result<bool, String> {
    Ok(blocked(pool).await?.contains(&chat_id))
}

async fn blocked(pool: &SqlitePool) -> Result<Vec<i64>, String> {
    Ok(repo::get_meta(pool, "telegram_blocked_chats")
        .await
        .map_err(err)?
        .and_then(|v| serde_json::from_str::<Vec<i64>>(&v).ok())
        .unwrap_or_default())
}

pub async fn block_chat(pool: &SqlitePool, chat_id: i64) -> Result<(), String> {
    let mut list = blocked(pool).await?;
    if !list.contains(&chat_id) {
        list.push(chat_id);
        repo::set_meta(pool, "telegram_blocked_chats", &serde_json::to_string(&list).map_err(err)?).await.map_err(err)?;
    }
    Ok(())
}

pub async fn unblock_chat(pool: &SqlitePool, chat_id: i64) -> Result<(), String> {
    let mut list = blocked(pool).await?;
    list.retain(|c| *c != chat_id);
    repo::set_meta(pool, "telegram_blocked_chats", &serde_json::to_string(&list).map_err(err)?).await.map_err(err)?;
    Ok(())
}

// ------------------------------------------------------------------ persistence

#[derive(Debug, Clone)]
pub struct Registration {
    pub chat_id: i64,
    pub profile_id: String,
    pub state: String,
    pub locale: Locale,
    pub challenge: Option<String>,
    pub started_at: String,
    pub updated_at: String,
}

const COLS: &str = "chat_id, profile_id, state, locale, challenge, started_at, updated_at";

fn row_to_registration(r: &sqlx::sqlite::SqliteRow) -> Registration {
    Registration {
        chat_id: r.get("chat_id"),
        profile_id: r.get("profile_id"),
        state: r.get("state"),
        locale: Locale::parse_or_default(&r.get::<String, _>("locale")),
        challenge: r.get("challenge"),
        started_at: r.get("started_at"),
        updated_at: r.get("updated_at"),
    }
}

pub async fn get(pool: &SqlitePool, chat_id: i64) -> Result<Option<Registration>, String> {
    let row = sqlx::query(&format!("SELECT {COLS} FROM mm_registrations WHERE chat_id = ?")).bind(chat_id).fetch_optional(pool).await.map_err(err)?;
    Ok(row.as_ref().map(row_to_registration))
}

/// Whether this chat is in the middle of a registration.
pub async fn active(pool: &SqlitePool, chat_id: i64) -> Result<bool, String> {
    Ok(get(pool, chat_id).await?.map_or(false, |r| ACTIVE_STATES.contains(&r.state.as_str())))
}

fn nonce() -> String {
    let mut rng = rand::rngs::OsRng;
    let mut bytes = [0u8; 16];
    rng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

async fn put(pool: &SqlitePool, chat_id: i64, user_id: i64, username: Option<&str>, profile_id: &str, state: &str, locale: Locale, challenge: &str) -> Result<(), String> {
    let now = repo::now_str();
    sqlx::query(
        "INSERT INTO mm_registrations (chat_id, telegram_user_id, username, profile_id, state, locale, challenge, started_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(chat_id) DO UPDATE SET telegram_user_id = excluded.telegram_user_id, username = excluded.username,
             profile_id = excluded.profile_id, state = excluded.state, locale = excluded.locale, challenge = excluded.challenge,
             started_at = excluded.started_at, updated_at = excluded.updated_at, completed_at = NULL, archived_at = NULL",
    )
    .bind(chat_id).bind(user_id).bind(username).bind(profile_id).bind(state).bind(locale.code()).bind(challenge)
    .bind(&now).bind(&now)
    .execute(pool).await.map_err(err)?;
    Ok(())
}

async fn set_state(pool: &SqlitePool, chat_id: i64, state: &str) -> Result<(), String> {
    sqlx::query("UPDATE mm_registrations SET state = ?, updated_at = ? WHERE chat_id = ?")
        .bind(state).bind(repo::now_str()).bind(chat_id).execute(pool).await.map_err(err)?;
    Ok(())
}

async fn set_locale(pool: &SqlitePool, chat_id: i64, locale: Locale) -> Result<(), String> {
    sqlx::query("UPDATE mm_registrations SET locale = ?, updated_at = ? WHERE chat_id = ?")
        .bind(locale.code()).bind(repo::now_str()).bind(chat_id).execute(pool).await.map_err(err)?;
    Ok(())
}

// ------------------------------------------------------------------ admission and throttling

enum Admission {
    Allowed,
    Blocked,
    DailyLimit,
    HourlyLimit,
}

async fn purge_events(pool: &SqlitePool) -> Result<(), String> {
    let cutoff = (Utc::now() - Duration::days(1)).to_rfc3339();
    sqlx::query("DELETE FROM mm_registration_events WHERE at < ?").bind(cutoff).execute(pool).await.map_err(err)?;
    Ok(())
}

async fn admit(pool: &SqlitePool, chat_id: i64) -> Result<Admission, String> {
    if is_blocked(pool, chat_id).await? {
        return Ok(Admission::Blocked);
    }
    purge_events(pool).await?;
    let today = format!("{}%", Utc::now().format("%Y-%m-%d"));
    let started_today: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_registrations WHERE started_at LIKE ?")
        .bind(&today).fetch_one(pool).await.map_err(err)?;
    if started_today >= per_day(pool).await? {
        return Ok(Admission::DailyLimit);
    }
    let since = (Utc::now() - Duration::hours(1)).to_rfc3339();
    let recent: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_registration_events WHERE kind = 'start' AND at >= ?")
        .bind(&since).fetch_one(pool).await.map_err(err)?;
    if recent >= NEW_CHATS_PER_HOUR {
        return Ok(Admission::HourlyLimit);
    }
    sqlx::query("INSERT INTO mm_registration_events (chat_id, kind, at) VALUES (?, 'start', ?)")
        .bind(chat_id).bind(repo::now_str()).execute(pool).await.map_err(err)?;
    Ok(Admission::Allowed)
}

/// Spend one of the chat's per-minute allowance; `true` means it is over and the message should be refused.
pub async fn throttled(pool: &SqlitePool, chat_id: i64) -> Result<bool, String> {
    purge_events(pool).await?;
    let since = (Utc::now() - Duration::minutes(1)).to_rfc3339();
    sqlx::query("INSERT INTO mm_registration_events (chat_id, kind, at) VALUES (?, 'message', ?)")
        .bind(chat_id).bind(repo::now_str()).execute(pool).await.map_err(err)?;
    let recent: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_registration_events WHERE chat_id = ? AND kind = 'message' AND at >= ?")
        .bind(chat_id).bind(&since).fetch_one(pool).await.map_err(err)?;
    Ok(recent > MESSAGES_PER_MINUTE)
}

// ------------------------------------------------------------------ entry point

fn language_keyboard() -> super::types::Keyboard {
    vec![vec![button("English", "reg:lang:en"), button("فارسی", "reg:lang:fa")]]
}

fn consent_prompt(chat_id: i64, locale: Locale) -> Reply {
    Reply::with_keyboard(
        chat_id,
        render::consent_text(locale),
        vec![vec![button(locale.pick("I agree", "موافقم"), "reg:consent:y"), button(locale.pick("No thanks", "نه، ممنون"), "reg:consent:n")]],
    )
}

fn challenge_prompt(chat_id: i64, locale: Locale, challenge: &str) -> Reply {
    Reply::with_keyboard(
        chat_id,
        render::registration_challenge_text(locale),
        vec![vec![button(render::registration_challenge_button(locale), format!("reg:human:{challenge}"))]],
    )
}

/// `/start` in a chat that is not linked. Creates the draft profile and the link, then asks for a language.
pub async fn start(pool: &SqlitePool, chat_id: i64, user_id: i64, username: Option<&str>, locale: Locale) -> R {
    match admit(pool, chat_id).await? {
        Admission::Blocked => return Ok(vec![]),
        Admission::DailyLimit | Admission::HourlyLimit => return Ok(vec![Reply::text(chat_id, render::registration_paused_text(locale))]),
        Admission::Allowed => {}
    }
    let profile_id = uuid::Uuid::new_v4().to_string();
    MmRepository::insert_profile_with_status(pool, &Profile::new(&profile_id), "draft").await.map_err(err)?;
    if let Err(e) = repo::create_link(pool, &profile_id, chat_id, user_id, username, locale).await {
        let _ = MmRepository::delete_profile(pool, &profile_id).await;
        return Err(format!("{e:?}"));
    }
    let challenge = nonce();
    put(pool, chat_id, user_id, username, &profile_id, "awaiting_language", locale, &challenge).await?;
    MmRepository::audit_as(pool, Actor::Candidate, "registration_started", "profile", &profile_id, None).await;
    Ok(vec![Reply::with_keyboard(chat_id, render::registration_language_text(locale), language_keyboard())])
}

/// Re-send whatever the person is waiting for, so a duplicate `/start` never loses their place.
pub async fn resume(pool: &SqlitePool, link: &Link) -> R {
    let Some(reg) = get(pool, link.chat_id).await? else {
        // An invited profile that never finished consent, or an already completed one: the old welcome is right.
        let stored = MmRepository::get_profile(pool, &link.profile_id).await.map_err(err)?;
        let show = repo::show_first_name(pool).await.map_err(err)?;
        let name = stored.map_or_else(
            || link.locale.pick("there", "دوست عزیز").to_string(),
            |p| matchmaking_core::first_name_for(&p.profile, show, link.locale),
        );
        return Ok(vec![Reply::text(link.chat_id, render::welcome_text(link.locale, &name))]);
    };
    let chat_id = link.chat_id;
    let loc = link.locale;
    match reg.state.as_str() {
        "awaiting_language" => Ok(vec![Reply::with_keyboard(chat_id, render::registration_language_text(loc), language_keyboard())]),
        "awaiting_challenge" => {
            let challenge = reg.challenge.unwrap_or_else(nonce);
            Ok(vec![challenge_prompt(chat_id, loc, &challenge)])
        }
        "awaiting_consent" => Ok(vec![consent_prompt(chat_id, loc)]),
        "collecting" => match repo::get_state(pool, chat_id).await.map_err(err)? {
            Some(st) if state_str(&st, "flow").as_deref() == Some("register") => {
                let regs = MmRepository::registry(pool).await.map_err(err)?;
                let Some(key) = state_str(&st, "current") else { return begin_wizard(pool, link).await };
                match regs.get(&key).cloned() {
                    Some(def) => Ok(vec![ask_field(chat_id, loc, &def, &state_list(&st, "multi"))]),
                    None => begin_wizard(pool, link).await,
                }
            }
            _ => begin_wizard(pool, link).await,
        },
        _ => Ok(vec![Reply::text(chat_id, render::registration_closed_text(loc))]),
    }
}

// ------------------------------------------------------------------ buttons

/// Handles `reg:*` button presses.
pub async fn callback(pool: &SqlitePool, link: &Link, cb_id: &str, rest: &str) -> R {
    let mut out: Vec<Reply> = vec![];
    let chat_id = link.chat_id;
    let loc = link.locale;
    let reg = match get(pool, chat_id).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: Some(render::registration_button_stale_text(loc)) });
            return Ok(out);
        }
        Err(e) => return Err(e),
    };
    if !ACTIVE_STATES.contains(&reg.state.as_str()) {
        out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: Some(render::registration_button_stale_text(loc)) });
        return Ok(out);
    }
    let result = async {
        if let Some(code) = rest.strip_prefix("lang:") {
            let Some(chosen) = Locale::parse(code) else {
                out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: Some(render::registration_button_stale_text(loc)) });
                return Ok(());
            };
            repo::set_language(pool, &link.profile_id, chosen).await.map_err(err)?;
            set_locale(pool, chat_id, chosen).await?;
            if reg.state == "awaiting_language" || reg.state == "awaiting_challenge" {
                set_state(pool, chat_id, "awaiting_challenge").await?;
                let challenge = reg.challenge.clone().unwrap_or_else(nonce);
                out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: None });
                out.push(challenge_prompt(chat_id, chosen, &challenge));
            } else {
                out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: None });
                out.push(Reply::text(chat_id, render::language_changed_text(chosen)));
            }
            return Ok(());
        }
        if let Some(given) = rest.strip_prefix("human:") {
            if reg.state != "awaiting_challenge" || reg.challenge.as_deref() != Some(given) {
                out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: Some(render::registration_button_stale_text(loc)) });
                return Ok(());
            }
            set_state(pool, chat_id, "awaiting_consent").await?;
            out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: None });
            out.push(consent_prompt(chat_id, loc));
            return Ok(());
        }
        match rest {
            "consent:y" => {
                if reg.state != "awaiting_consent" {
                    out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: Some(render::registration_button_stale_text(loc)) });
                    return Ok(());
                }
                repo::set_consent(pool, &link.profile_id).await.map_err(err)?;
                MmRepository::audit_as(pool, Actor::Candidate, "telegram_consent", "profile", &link.profile_id, Some(&format!("v{}", repo::CONSENT_VERSION))).await;
                set_state(pool, chat_id, "collecting").await?;
                let fresh = Link { consented: true, ..link.clone() };
                out.extend(begin_wizard(pool, &fresh).await?);
                return Ok(());
            }
            "consent:n" => {
                discard(pool, &reg.profile_id).await?;
                out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: None });
                out.push(Reply::text(chat_id, render::consent_declined_text(loc)));
                return Ok(());
            }
            "photo:skip" => {
                out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: Some(render::registration_photo_skipped_text(loc)) });
                return Ok(());
            }
            _ => {
                out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: Some(render::registration_button_stale_text(loc)) });
                return Ok(());
            }
        }
    }
    .await;
    result.map(|()| out)
}

// ------------------------------------------------------------------ the wizard

async fn begin_wizard(pool: &SqlitePool, link: &Link) -> R {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let p = MmRepository::get_profile(pool, &link.profile_id).await.map_err(err)?.ok_or("Profile not found")?;
    let ctx = completion_ctx(pool, &link.profile_id).await?;
    let queue = editable_queue(&p.profile, &reg, &ctx);
    let out = vec![Reply::text(link.chat_id, render::registration_welcome_text(link.locale))];
    next_question(pool, link, &reg, queue, out).await
}

pub(super) async fn next_question(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, mut queue: Vec<String>, mut out: Vec<Reply>) -> R {
    if let Some(replies) = maybe_start_children(pool, link, reg, "register", &queue).await? {
        out.extend(replies);
        return Ok(out);
    }
    if let Some(next) = queue.first().cloned() {
        repo::set_state(pool, link.chat_id, &json!({"flow": "register", "queue": queue, "current": next, "multi": []})).await.map_err(err)?;
        out.push(ask_field(link.chat_id, link.locale, reg.get(&next).ok_or("field missing")?, &[]));
        return Ok(out);
    }
    complete(pool, link, out).await
}

/// Move to the next question, or finish. Called by the shared `edit:` callback handling and by free text.
pub async fn advance(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, st: &Json, out: Vec<Reply>) -> R {
    let mut queue = state_list(st, "queue");
    if !queue.is_empty() {
        queue.remove(0);
    }
    next_question(pool, link, reg, queue, out).await
}

/// A free-text answer to the current question.
pub async fn text(pool: &SqlitePool, link: &Link, st: Json, text: &str) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let Some(key) = state_str(&st, "current") else { return begin_wizard(pool, link).await };
    let Some(def) = reg.get(&key).cloned() else { return begin_wizard(pool, link).await };
    let Some(value) = parse_typed(&def, text) else {
        return Ok(vec![Reply::text(chat_id, loc.pick("I could not read that.", "نتوانستم این را بخوانم.")), ask_field(chat_id, loc, &def, &state_list(&st, "multi"))]);
    };
    match save_answer_as(pool, link, &reg, &key, value, Actor::Candidate).await? {
        Err(msg) => Ok(vec![Reply::text(chat_id, format!("{} {}", loc.pick("That does not look right:", "این درست به نظر نمی‌رسد:"), render::esc(&msg))), ask_field(chat_id, loc, &def, &[])]),
        Ok(msg) => advance(pool, link, &reg, &st, vec![Reply::text(chat_id, msg)]).await,
    }
}

/// Whether this chat's registration has reached the collecting stage.
pub(super) async fn collecting(pool: &SqlitePool, chat_id: i64) -> Result<bool, String> {
    Ok(get(pool, chat_id).await?.map_or(false, |r| r.state == "collecting"))
}

/// The stored half of completion: activate the profile, queue the registration work, then stamp the row complete.
///
/// Order matters. Activation and the queue event happen before the conditional stamp, so a crash or a failed
/// enqueue leaves the row `collecting` and the sweep retries instead of losing the trigger. The stamp only matches
/// a row that is still `collecting`, so a second caller cannot activate or enqueue twice.
pub(super) async fn finish_stored(pool: &SqlitePool, link: &Link) -> Result<bool, String> {
    let chat_id = link.chat_id;
    MmRepository::set_status(pool, &link.profile_id, "active").await.map_err(err)?;
    crate::agent::scheduler::enqueue(pool, &link.profile_id, crate::agent::scheduler::Trigger::Registration)
        .await
        .map_err(err)?;
    let now = repo::now_str();
    let stamped = sqlx::query("UPDATE mm_registrations SET state = 'complete', completed_at = ?, updated_at = ? WHERE chat_id = ? AND state = 'collecting'")
        .bind(&now).bind(&now).bind(chat_id).execute(pool).await.map_err(err)?;
    if stamped.rows_affected() == 0 {
        return Ok(false);
    }
    repo::clear_state(pool, chat_id).await.map_err(err)?;
    MmRepository::audit_as(pool, Actor::Candidate, "register_profile", "profile", &link.profile_id, None).await;
    Ok(true)
}

pub(super) async fn complete(pool: &SqlitePool, link: &Link, mut out: Vec<Reply>) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let p = MmRepository::get_profile(pool, &link.profile_id).await.map_err(err)?.ok_or("Profile not found")?;
    let ctx = completion_ctx(pool, &link.profile_id).await?;
    let report = p.profile.completion_report(&reg, &ctx);
    if !report.is_complete() {
        repo::clear_state(pool, chat_id).await.map_err(err)?;
        let only_big5 = !report.issues.is_empty() && report.issues.iter().all(|issue| issue.field.starts_with("big5_"));
        if only_big5 {
            out.push(Reply::text(
                chat_id,
                loc.pick(
                    "Your profile is almost complete. Please answer the questionnaire with /questionnaires so your matchmaker can finish it.",
                    "پروفایل شما تقریباً کامل است. لطفاً با /questionnaires به پرسشنامه پاسخ دهید تا مشاورتان بتواند آن را کامل کند.",
                ),
            ));
        } else {
            let labels: Vec<String> = report
                .issues
                .iter()
                .filter_map(|issue| reg.get(&issue.field).map(|d| d.label_for(loc).to_string()))
                .collect();
            out.push(Reply::text(
                chat_id,
                match loc {
                    Locale::En => format!("Some details are still missing ({}). Send /edit to add them.", labels.join(", ")),
                    Locale::Fa => format!("برخی اطلاعات هنوز ناقص است ({}). برای افزودن آن‌ها /edit را بفرستید.", labels.join("، ")),
                },
            ));
        }
        return Ok(out);
    }
    finish_stored(pool, link).await?;
    out.push(Reply::with_keyboard(
        chat_id,
        render::registration_complete_text(loc),
        vec![vec![button(loc.pick("Skip", "رد کردن"), "reg:photo:skip")]],
    ));
    Ok(out)
}

/// `/stop` while a registration is unfinished: stop writing, archive the draft, drop the link.
pub async fn stop(pool: &SqlitePool, link: &Link) -> R {
    archive(pool, &link.profile_id, "registration_stopped").await?;
    repo::delete_link(pool, &link.profile_id).await.map_err(err)?;
    Ok(vec![Reply::text(link.chat_id, render::registration_stopped_text(link.locale))])
}

/// Consent declined: nothing should remain of the draft.
async fn discard(pool: &SqlitePool, profile_id: &str) -> Result<(), String> {
    sqlx::query("DELETE FROM mm_registrations WHERE profile_id = ?").bind(profile_id).execute(pool).await.map_err(err)?;
    repo::delete_link(pool, profile_id).await.map_err(err)?;
    MmRepository::delete_profile(pool, profile_id).await.map_err(err)?;
    MmRepository::audit_as(pool, Actor::Candidate, "registration_declined", "profile", profile_id, None).await;
    Ok(())
}

async fn archive(pool: &SqlitePool, profile_id: &str, action: &str) -> Result<(), String> {
    let now = repo::now_str();
    sqlx::query("UPDATE mm_registrations SET state = 'abandoned', archived_at = ?, updated_at = ? WHERE profile_id = ?")
        .bind(&now).bind(&now).bind(profile_id).execute(pool).await.map_err(err)?;
    MmRepository::set_status(pool, profile_id, "deactivated").await.map_err(err)?;
    MmRepository::audit_as(pool, Actor::Candidate, action, "profile", profile_id, None).await;
    Ok(())
}

// ------------------------------------------------------------------ reminders and expiry

fn older_than(at: &str, hours: i64) -> bool {
    DateTime::parse_from_rfc3339(at).map(|t| t < Utc::now() - Duration::hours(hours)).unwrap_or(true)
}

/// Called from the outbox loop every few minutes. Scripted, no model calls: a reminder, then an archive a week after
/// the draft was started.
pub async fn queue_reminders(pool: &SqlitePool) -> Result<usize, String> {
    let rows = sqlx::query(&format!("SELECT {COLS} FROM mm_registrations WHERE state IN ('awaiting_language','awaiting_challenge','awaiting_consent','collecting')"))
        .fetch_all(pool).await.map_err(err)?;
    let mut queued = 0;
    for row in rows {
        let reg = row_to_registration(&row);
        let Some(link) = repo::link_by_profile(pool, &reg.profile_id).await.map_err(err)? else { continue };
        if is_blocked(pool, reg.chat_id).await? {
            continue;
        }
        // A row can be complete-but-draft (for example, a crash between answering the last field and finishing).
        // Finish it here so the ~10-minute sweep repairs it instead of reminding and eventually archiving it.
        if reg.state == "collecting" {
            if let Some(p) = MmRepository::get_profile(pool, &reg.profile_id).await.map_err(err)? {
                let registry = MmRepository::registry(pool).await.map_err(err)?;
                let ctx = completion_ctx(pool, &reg.profile_id).await?;
                if p.profile.completion_report(&registry, &ctx).is_complete() {
                    if finish_stored(pool, &link).await? && link.notifications_enabled {
                        repo::enqueue(pool, &reg.profile_id, "registration_complete", &render::registration_completed_notice_text(reg.locale), None, None)
                            .await.map_err(err)?;
                        queued += 1;
                    }
                    continue;
                }
            }
        }
        if !link.notifications_enabled {
            continue;
        }
        if older_than(&reg.started_at, ARCHIVE_AFTER_DAYS * 24) {
            archive(pool, &reg.profile_id, "registration_expired").await?;
            repo::delete_link(pool, &reg.profile_id).await.map_err(err)?;
            continue;
        }
        let sent = repo::count_kind(pool, &reg.profile_id, "registration_reminder", None).await.map_err(err)?;
        let due = match sent {
            0 => older_than(&reg.updated_at, FIRST_REMINDER_HOURS),
            1 => repo::last_created(pool, &reg.profile_id, &["registration_reminder"], None).await.map_err(err)?.map_or(true, |at| older_than(&at, SECOND_REMINDER_AFTER_HOURS)),
            _ => false,
        };
        if due {
            repo::enqueue(pool, &reg.profile_id, "registration_reminder", &render::registration_reminder_text(reg.locale, sent >= 1), None, None)
                .await.map_err(err)?;
            queued += 1;
        }
    }
    Ok(queued)
}
