//! Self-service candidate intake (M13 phase 3).
//!
//! A chat without an invitation can register itself when the operator has opened registration. The wizard lives in
//! the same `mm_telegram_state` row the profile editor uses, so a restart resumes it, and every step is deterministic
//! (no model calls). Until the wizard finishes, the profile is a `draft`: every matching and scheduling path filters
//! on `status = 'active'`, so a half-finished profile can never be scored or introduced.
//!
//! Abuse is bounded per chat (messages per minute), per organization (new chats per hour) and per day, and a chat can
//! be blocked outright. An unfinished registration is reminded twice and archived after a week.

use super::engine::{
    ask_field_opts, completion_ctx, editable, maybe_start_children, parse_typed, save_answer_as, state_list, state_str,
};
use super::render;
use super::repo::{self, Link};
use super::types::{button, Reply};
use crate::mm::repository::MmRepository;
use chrono::{DateTime, Duration, Utc};
use matchmaking_core::{display_entry_in, display_value_in, Actor, FieldRegistry, Locale, Profile, Provenance, Value};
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

/// Whether the operator has opened registration in the config. Does not account for an anomaly suspension.
pub async fn configured_open(pool: &SqlitePool) -> Result<bool, String> {
    Ok(repo::get_meta(pool, "telegram_open_registration").await.map_err(err)?.map_or(false, |v| v == "1"))
}

/// Whether the anomaly monitor has suspended self-registration (invitations and existing chats are unaffected).
pub async fn suspended(pool: &SqlitePool) -> Result<bool, String> {
    let now = Utc::now().timestamp();
    Ok(repo::get_meta(pool, crate::runtime::ops::REGISTRATION_SUSPENDED_KEY)
        .await
        .map_err(err)?
        .and_then(|v| v.parse::<i64>().ok())
        .is_some_and(|until| until > now))
}

/// Open registration is off unless the operator turned it on (the config file, written by `provision`/boot) and the
/// anomaly monitor has not suspended it.
pub async fn enabled(pool: &SqlitePool) -> Result<bool, String> {
    Ok(configured_open(pool).await? && !suspended(pool).await?)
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

/// The blocked chat ids, for the staff settings screen.
pub async fn blocked_chats(pool: &SqlitePool) -> Result<Vec<i64>, String> {
    blocked(pool).await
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

fn consent_prompt(chat_id: i64, locale: Locale) -> Reply {
    Reply::with_keyboard(
        chat_id,
        render::consent_text(locale),
        vec![vec![button(locale.pick("Agree and continue", "پذیرش و ادامه"), "reg:consent:y"), button(locale.pick("Decline consent", "رد رضایت"), "reg:consent:n")]],
    )
}

fn challenge_prompt(chat_id: i64, locale: Locale, challenge: &str) -> Reply {
    Reply::with_keyboard(
        chat_id,
        render::registration_challenge_text(locale),
        vec![vec![button(render::registration_challenge_button(locale), format!("reg:human:{challenge}"))]],
    )
}

pub(super) async fn onboarding_locale(pool: &SqlitePool, chat_id: i64, hint: Option<&str>) -> Result<Locale, String> {
    let saved = repo::get_state(pool, chat_id).await.map_err(err)?;
    Ok(saved.as_ref().filter(|state| state["flow"] == "onboarding_locale")
        .and_then(|state| state["language"].as_str()).and_then(Locale::parse)
        .or_else(|| hint.and_then(Locale::parse)).unwrap_or(Locale::Fa))
}

pub(super) async fn choose_onboarding_locale(pool: &SqlitePool, chat_id: i64, locale: Locale) -> Result<bool, String> {
    if is_blocked(pool, chat_id).await? {
        return Ok(false);
    }
    let result = sqlx::query(
        "INSERT INTO mm_telegram_state (chat_id, state, updated_at)
         SELECT ?, ?, ? WHERE EXISTS (SELECT 1 FROM mm_onboarding_sessions WHERE chat_id = ?)
         AND NOT EXISTS (SELECT 1 FROM mm_telegram_links WHERE chat_id = ?)
         ON CONFLICT(chat_id) DO UPDATE SET state = excluded.state, updated_at = excluded.updated_at",
    ).bind(chat_id).bind(json!({"flow":"onboarding_locale", "language":locale.code()}).to_string())
        .bind(repo::now_str()).bind(chat_id).bind(chat_id).execute(pool).await.map_err(err)?;
    Ok(result.rows_affected() == 1)
}

pub async fn start(pool: &SqlitePool, chat_id: i64, user_id: i64, username: Option<&str>, locale: Locale) -> R {
    let approved = sqlx::query("UPDATE mm_onboarding_sessions SET state = 'checking', updated_at = ? WHERE chat_id = ? AND telegram_user_id = ? AND state = 'approved_new'")
        .bind(repo::now_str()).bind(chat_id).bind(user_id).execute(pool).await.map_err(err)?;
    if approved.rows_affected() == 1 {
        match create_consented_draft(pool, chat_id, user_id, username).await {
            Ok(replies) => {
                sqlx::query("DELETE FROM mm_onboarding_sessions WHERE chat_id = ?").bind(chat_id).execute(pool).await.map_err(err)?;
                return Ok(replies);
            }
            Err(error) => {
                sqlx::query("UPDATE mm_onboarding_sessions SET state = 'approved_new' WHERE chat_id = ? AND state = 'checking'")
                    .bind(chat_id).execute(pool).await.map_err(err)?;
                return Err(error);
            }
        }
    }
    if sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM mm_onboarding_sessions WHERE chat_id = ?)")
        .bind(chat_id).fetch_one(pool).await.map_err(err)? {
        return onboarding_prompt(pool, chat_id).await;
    }
    match admit(pool, chat_id).await? {
        Admission::Blocked => return Ok(vec![]),
        Admission::DailyLimit => return Ok(vec![Reply::text(chat_id, render::registration_paused_text(locale))]),
        Admission::HourlyLimit => return Ok(vec![Reply::text(chat_id, render::registration_busy_text(locale))]),
        Admission::Allowed => {}
    }
    let challenge = nonce();
    let inserted = sqlx::query("INSERT INTO mm_onboarding_sessions (chat_id, telegram_user_id, state, challenge, created_at, updated_at) VALUES (?, ?, 'human', ?, ?, ?) ON CONFLICT(chat_id) DO NOTHING")
        .bind(chat_id).bind(user_id).bind(&challenge).bind(repo::now_str()).bind(repo::now_str()).execute(pool).await.map_err(err)?;
    if inserted.rows_affected() == 1 {
        choose_onboarding_locale(pool, chat_id, locale).await?;
    }
    onboarding_prompt(pool, chat_id).await
}

fn phone_key(input: &str) -> Option<String> {
    let digits = super::engine::normalize_digits(input);
    let digits: String = digits.chars().filter_map(|ch| match ch {
        '0'..='9' => Some(ch),
        '۰'..='۹' => char::from_u32('0' as u32 + ch as u32 - '۰' as u32),
        '٠'..='٩' => char::from_u32('0' as u32 + ch as u32 - '٠' as u32),
        _ => None,
    }).collect();
    (digits.len() >= 10).then(|| digits[digits.len()-10..].to_owned())
}

const OWNERSHIP_QUESTIONS: [(&str, &str, &str); 3] = [
    ("city", "Which city do you live in?", "شهر محل سکونت شما چیست؟"),
    ("birth_city", "Which city were you born in?", "شهر محل تولد شما چیست؟"),
    ("siblings_count", "How many siblings do you have?", "چند خواهر و برادر دارید؟"),
];

fn ownership_answer(value: &Value) -> Option<String> {
    match value {
        Value::Text(text) => {
            let key = ownership_text(text);
            (!key.is_empty()).then_some(key)
        }
        Value::Num(number) if number.is_finite() && *number >= 0.0 && number.fract() == 0.0 => Some(number.to_string()),
        _ => None,
    }
}

pub(crate) fn ownership_text(input: &str) -> String {
    input.chars().filter(|character| !character.is_whitespace() && *character != '\u{200c}')
        .map(|character| match character {
            'ي' | 'ى' => 'ی',
            'ك' => 'ک',
            '۰'..='۹' => char::from_u32('0' as u32 + character as u32 - '۰' as u32).unwrap(),
            '٠'..='٩' => char::from_u32('0' as u32 + character as u32 - '٠' as u32).unwrap(),
            other => other.to_ascii_lowercase(),
        }).collect()
}

async fn attach_existing(pool: &SqlitePool, chat_id: i64, username: Option<&str>, profile_id: &str) -> Result<Option<Vec<Reply>>, String> {
    let locale = onboarding_locale(pool, chat_id, None).await?;
    match repo::create_link(pool, profile_id, chat_id, chat_id, username, locale).await {
        Ok(()) => {}
        Err(repo::LinkError::Db(error)) => return Err(error),
        Err(_) => return Ok(None),
    }
    repo::set_consent(pool, profile_id).await.map_err(err)?;
    crate::mm::invite::release(pool, profile_id).await.map_err(err)?;
    sqlx::query("DELETE FROM mm_onboarding_sessions WHERE chat_id = ?").bind(chat_id).execute(pool).await.map_err(err)?;
    repo::clear_state(pool, chat_id).await.map_err(err)?;
    let link = repo::link_by_chat(pool, chat_id).await.map_err(err)?.ok_or("Link not found")?;
    Ok(Some(super::home::open(pool, &link, None).await?))
}

pub(super) async fn onboarding_answer(pool: &SqlitePool, chat_id: i64, username: Option<&str>, text: &str) -> Result<Option<Vec<Reply>>, String> {
    let Some((ids, index, failures)) = sqlx::query_as::<_, (String, i64, i64)>("SELECT candidate_profile_ids, question_index, attempts FROM mm_onboarding_sessions WHERE chat_id = ? AND state = 'questions'")
        .bind(chat_id).fetch_optional(pool).await.map_err(err)? else {
        let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM mm_onboarding_sessions WHERE chat_id = ? AND state = 'contact')")
            .bind(chat_id).fetch_one(pool).await.map_err(err)?;
        if !waiting {
            return Ok(None);
        }
        if text.contains('\n') && review_name_and_birth_date(pool, chat_id, text).await? {
            return onboarding_prompt(pool, chat_id).await.map(Some);
        }
        return onboarding_phone(pool, chat_id, username, Some(text)).await.map(Some);
    };
    let index = index as usize;
    let ids: Vec<String> = serde_json::from_str(&ids).map_err(err)?;
    let [profile_id] = ids.as_slice() else { return Err("Invalid ownership challenge".into()) };
    let (field, _, _) = OWNERSHIP_QUESTIONS.get(index).ok_or("Invalid ownership question")?;
    let profile = MmRepository::get_profile(pool, profile_id).await.map_err(err)?;
    let expected = profile.as_ref().filter(|stored| stored.status == "active")
        .and_then(|stored| stored.profile.get(field)).and_then(ownership_answer);
    let correct = expected.is_some_and(|answer| answer == ownership_text(text));
    if index + 1 < OWNERSHIP_QUESTIONS.len() {
        sqlx::query("UPDATE mm_onboarding_sessions SET question_index = question_index + 1, attempts = attempts + ?, updated_at = ? WHERE chat_id = ? AND state = 'questions' AND question_index = ?")
            .bind(i64::from(!correct)).bind(repo::now_str()).bind(chat_id).bind(index as i64).execute(pool).await.map_err(err)?;
    } else {
        let verified = correct && failures == 0;
        let changed = sqlx::query("UPDATE mm_onboarding_sessions SET state = 'review', review_reason = 'Ownership challenge did not establish a link', attempts = attempts + ?, locked_until = ?, updated_at = ? WHERE chat_id = ? AND state = 'questions' AND question_index = ?")
            .bind(i64::from(!correct)).bind((!verified).then(|| (Utc::now() + Duration::hours(24)).to_rfc3339()))
            .bind(repo::now_str()).bind(chat_id).bind(index as i64).execute(pool).await.map_err(err)?;
        if changed.rows_affected() == 1 && verified {
            if let Some(replies) = attach_existing(pool, chat_id, username, profile_id).await? {
                return Ok(Some(replies));
            }
        }
    }
    Ok(Some(onboarding_prompt(pool, chat_id).await?))
}

async fn review_name_and_birth_date(pool: &SqlitePool, chat_id: i64, text: &str) -> Result<bool, String> {
    let registry = MmRepository::registry(pool).await.map_err(err)?;
    let Some(name) = matchmaking_core::labelled_raw(&registry, text, "full_name").map(|raw| ownership_text(&raw)).filter(|name| !name.is_empty()) else { return Ok(false) };
    let Some(date) = matchmaking_core::labelled_raw(&registry, text, "date_of_birth")
        .and_then(|raw| matchmaking_core::jalaali::parse_date_input(&raw)) else { return Ok(false) };
    let mut ids = Vec::new();
    for stored in MmRepository::list_profiles(pool, false).await.map_err(err)? {
        if stored.status == "active"
            && matches!(stored.profile.get("full_name"), Some(Value::Text(value)) if ownership_text(value) == name)
            && matches!(stored.profile.get("date_of_birth"), Some(Value::Text(value)) if ownership_text(value) == date)
        {
            ids.push(stored.profile.id);
        }
    }
    if ids.is_empty() {
        return Ok(false);
    }
    let result = sqlx::query("UPDATE mm_onboarding_sessions SET state = 'review', candidate_profile_ids = ?,
        match_type = 'Name and birth date', review_reason = 'Insufficient ownership evidence', updated_at = ?
        WHERE chat_id = ? AND state = 'contact'")
        .bind(serde_json::to_string(&ids).map_err(err)?).bind(repo::now_str()).bind(chat_id).execute(pool).await.map_err(err)?;
    Ok(result.rows_affected() != 0)
}

pub(super) async fn onboarding_phone(pool: &SqlitePool, chat_id: i64, username: Option<&str>, phone: Option<&str>) -> R {
    let locale = onboarding_locale(pool, chat_id, None).await?;
    let phone = match phone {
        Some(raw) => match super::engine::typed_phone(raw).and_then(|value| phone_key(&value)) {
            Some(key) => Some(key),
            None => {
                let mut replies = vec![Reply::text(chat_id, render::phone_invalid_text(locale))];
                replies.extend(onboarding_prompt(pool, chat_id).await?);
                return Ok(replies);
            }
        },
        None => None,
    };
    let claimed = sqlx::query("UPDATE mm_onboarding_sessions SET state = 'checking', updated_at = ? WHERE chat_id = ? AND state = 'contact'")
        .bind(repo::now_str()).bind(chat_id).execute(pool).await.map_err(err)?;
    if claimed.rows_affected() == 0 {
        return onboarding_prompt(pool, chat_id).await;
    }
    let verified: Vec<String> = sqlx::query_scalar("SELECT profile_id FROM mm_telegram_identities WHERE telegram_user_id = ?")
        .bind(chat_id).fetch_all(pool).await.map_err(err)?;
    let mut matches = Vec::new();
    for stored in MmRepository::list_profiles(pool, false).await.map_err(err)? {
        if stored.status != "active" { continue; }
        let profile = stored.profile;
        let id = verified.contains(&profile.id);
        let number = phone.as_ref().is_some_and(|expected|
            matches!(profile.get("phone"), Some(Value::Text(value)) if phone_key(value).as_ref() == Some(expected)));
        let handle = username.is_some_and(|actual|
            matches!(profile.get("telegram_username"), Some(Value::Text(value)) if value.trim().trim_start_matches('@').eq_ignore_ascii_case(actual)));
        if id || number || handle {
            let linked = repo::link_by_profile(pool, &profile.id).await.map_err(err)?.is_some();
            let has_identity = sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM mm_telegram_identities WHERE profile_id = ?)")
                .bind(&profile.id).fetch_one(pool).await.map_err(err)?;
            let has_username = matches!(profile.get("telegram_username"), Some(Value::Text(value)) if !value.trim().is_empty());
            let can_challenge = !linked && number && !has_username && !has_identity
                && OWNERSHIP_QUESTIONS.iter().all(|(field, ..)| profile.get(field).and_then(ownership_answer).is_some());
            let evidence = if id { "Verified Telegram ID" } else if number && handle { "Phone and Telegram username" } else if number { "Phone" } else { "Telegram username" };
            let reason = if linked { "Profile already linked" } else if !number && handle { "Username alone" } else { "Insufficient ownership evidence" };
            matches.push((profile.id, !linked && (id || (number && handle)), can_challenge, evidence, reason));
        }
    }
    if let [(id, true, ..)] = matches.as_slice() {
        if let Some(replies) = attach_existing(pool, chat_id, username, id).await? {
            return Ok(replies);
        }
    }
    if !matches.is_empty() {
        let state = if matches!(matches.as_slice(), [(_, false, true, ..)]) { "questions" } else { "review" };
        let (evidence, reason) = match matches.as_slice() {
            [(_, _, _, evidence, reason)] => (*evidence, *reason),
            _ => ("Multiple matches", "More than one active profile matched"),
        };
        let ids: Vec<_> = matches.into_iter().map(|(id, ..)| id).collect();
        sqlx::query("UPDATE mm_onboarding_sessions SET state = ?, candidate_profile_ids = ?, match_type = ?, review_reason = ?, updated_at = ? WHERE chat_id = ?")
            .bind(state).bind(serde_json::to_string(&ids).map_err(err)?).bind(evidence).bind(reason).bind(repo::now_str()).bind(chat_id).execute(pool).await.map_err(err)?;
        return onboarding_prompt(pool, chat_id).await;
    }
    let replies = if enabled(pool).await? {
        create_consented_draft(pool, chat_id, chat_id, username).await?
    } else {
        vec![Reply::text(chat_id, render::unlinked_text(locale))]
    };
    sqlx::query("DELETE FROM mm_onboarding_sessions WHERE chat_id = ?").bind(chat_id).execute(pool).await.map_err(err)?;
    Ok(replies)
}

pub(super) async fn onboarding_prompt(pool: &SqlitePool, chat_id: i64) -> R {
    let state: Option<(String, String, i64)> = sqlx::query_as("SELECT state, challenge, question_index FROM mm_onboarding_sessions WHERE chat_id = ?")
        .bind(chat_id).fetch_optional(pool).await.map_err(err)?;
    let locale = onboarding_locale(pool, chat_id, None).await?;
    let stage = state.as_ref().map(|entry| entry.0.as_str());
    let mut reply = match stage {
        Some("human") => {
            let mut reply = challenge_prompt(chat_id, locale, &state.as_ref().unwrap().1);
            if let Reply::Send { keyboard: Some(keyboard), .. } = &mut reply {
                keyboard.extend(super::engine::language_keyboard());
            }
            reply
        }
        Some("consent") => consent_prompt(chat_id, locale),
        Some("contact") => Reply::with_keyboard(
            chat_id,
            locale.pick("To find your existing profile, enter your phone number, for example +989121234567.", "برای پیدا کردن پروفایل قبلی، شماره تلفن خود را تایپ کنید (مثلاً ۰۹۱۲۱۲۳۴۵۶۷)."),
            vec![vec![button(locale.pick("Continue without phone number", "ادامه بدون شماره تلفن"), "reg:phone:skip")]],
        ),
        Some("review") => {
            let next = locale.pick("Your matchmaker will review your request. You’ll receive an update here.", "مشاورتان درخواست شما را بررسی می‌کند و نتیجه در همین گفتگو اعلام می‌شود.");
            if repo::link_by_chat(pool, chat_id).await.map_err(err)?.is_some_and(|link| link.consented) {
                Reply::with_keyboard(chat_id, next, vec![vec![button(locale.pick("Message my matchmaker", "پیام به مشاورم"), "home:msg")]])
            } else {
                Reply::text(chat_id, format!("{next}\n{}\n/help", locale.pick("For help, send:", "برای راهنمایی بفرستید:")))
            }
        }
        Some("code_required") => Reply::text(chat_id, identity_decision_text("code_required", locale)),
        Some("questions") => {
            let index = state.as_ref().unwrap().2 as usize;
            let (_, en, fa) = OWNERSHIP_QUESTIONS.get(index).ok_or("Invalid ownership question")?;
            Reply::with_keyboard(chat_id, format!("{}\n\n{}", position(locale, "Question", "پرسش", index + 1, OWNERSHIP_QUESTIONS.len()), locale.pick(en, fa)),
                vec![vec![button(locale.pick("Cancel", "لغو"), "reg:cancel")]])
        }
        _ => Reply::text(chat_id, render::unlinked_text(locale)),
    };
    if let Some(step) = match stage { Some("human") => Some(1), Some("consent") => Some(2), Some("contact" | "questions") => Some(3), _ => None } {
        reply = with_note(reply, Some(position(locale, "Step", "مرحله", step, 3)));
    }
    Ok(vec![reply])
}

fn position(loc: Locale, en: &str, fa: &str, index: usize, total: usize) -> String {
    matchmaking_core::localize_digits(loc, &format!("{} {index} {} {total}", loc.pick(en, fa), loc.pick("of", "از")))
}

pub(super) async fn cancel_ownership(pool: &SqlitePool, chat_id: i64) -> Result<bool, String> {
    Ok(sqlx::query("DELETE FROM mm_onboarding_sessions WHERE chat_id=? AND state='questions'")
        .bind(chat_id).execute(pool).await.map_err(err)?.rows_affected() == 1)
}

pub(super) fn identity_decision_text(decision: &str, locale: Locale) -> &'static str {
    if decision == "approved_new" {
        locale.pick("Your matchmaker approved your registration. Send /start to continue.", "مشاور ثبت‌نام جدید شما را تأیید کرد. برای ادامه: /start")
    } else {
        locale.pick("Ask your matchmaker for an invitation code to register.", "مشاور از شما خواسته است با کد دعوت ثبت‌نام کنید. لطفاً کد را از مشاور خود بگیرید.")
    }
}

#[derive(serde::Serialize)]
pub struct IdentityReview {
    pub chat_id: i64,
    pub profile_ids: Vec<String>,
    pub locked_until: Option<String>,
    pub reason: String,
    pub match_type: String,
}

impl IdentityReview {
    pub(crate) fn localized(mut self, locale: Locale) -> Self {
        self.reason = match self.reason.as_str() {
            "Ownership challenge did not establish a link" => locale.pick("Ownership challenge did not establish a link", "پرسش‌های مالکیت، تعلق پروفایل را تأیید نکرد"),
            "Insufficient ownership evidence" => locale.pick("Insufficient ownership evidence", "شواهد مالکیت کافی نیست"),
            "Profile already linked" => locale.pick("Profile already linked", "پروفایل قبلاً متصل شده است"),
            "Username alone" => locale.pick("Username alone", "فقط نام کاربری مطابقت دارد"),
            "More than one active profile matched" => locale.pick("More than one active profile matched", "بیش از یک پروفایل فعال مطابقت دارد"),
            _ => locale.pick("Legacy review", "بررسی قدیمی"),
        }.into();
        self.match_type = match self.match_type.as_str() {
            "Verified Telegram ID" => locale.pick("Verified Telegram ID", "شناسهٔ تأییدشدهٔ تلگرام"),
            "Phone and Telegram username" => locale.pick("Phone and Telegram username", "شماره تلفن و نام کاربری تلگرام"),
            "Phone" => locale.pick("Phone", "شماره تلفن"),
            "Telegram username" => locale.pick("Telegram username", "نام کاربری تلگرام"),
            "Multiple matches" => locale.pick("Multiple matches", "چند تطابق"),
            "Name and birth date" => locale.pick("Name and birth date", "نام و تاریخ تولد"),
            _ => locale.pick("Unknown", "نامشخص"),
        }.into();
        self
    }
}

pub(crate) async fn identity_reviews(pool: &SqlitePool) -> Result<Vec<IdentityReview>, String> {
    let rows: Vec<(i64, String, Option<String>, String, String)> = sqlx::query_as(
        "SELECT chat_id, candidate_profile_ids, locked_until, review_reason, match_type FROM mm_onboarding_sessions WHERE state = 'review' ORDER BY updated_at LIMIT 20",
    ).fetch_all(pool).await.map_err(err)?;
    rows.into_iter().map(|(chat_id, ids, locked_until, reason, match_type)| Ok(IdentityReview {
        chat_id, profile_ids: serde_json::from_str(&ids).map_err(err)?, locked_until, reason, match_type,
    })).collect()
}

pub(crate) async fn resolve_identity_review(pool: &SqlitePool, chat_id: i64, action: &str, profile_id: Option<&str>, staff_chat_id: Option<i64>) -> Result<(), String> {
    let locale = onboarding_locale(pool, chat_id, None).await?;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(err)?;
    let (user_id, ids): (i64, String) = sqlx::query_as(
        "SELECT telegram_user_id, candidate_profile_ids FROM mm_onboarding_sessions WHERE chat_id = ? AND state = 'review'",
    ).bind(chat_id).fetch_optional(&mut *tx).await.map_err(err)?.ok_or("This identity review is no longer open")?;
    let now = repo::now_str();
    let (next, entity_id) = match action {
        "link" => {
            let profile_id = profile_id.ok_or("Choose a matching profile")?;
            let ids: Vec<String> = serde_json::from_str(&ids).map_err(err)?;
            if !ids.iter().any(|id| id == profile_id) {
                return Err("Profile is not part of this review".into());
            }
            let linked = sqlx::query(
                "INSERT INTO mm_telegram_links (profile_id, chat_id, telegram_user_id, linked_at, language)
                 SELECT id, ?, ?, ?, ? FROM mm_profiles WHERE id = ? AND status = 'active' AND org_id = ?
                 ON CONFLICT DO NOTHING",
            ).bind(chat_id).bind(user_id).bind(&now).bind(locale.code()).bind(profile_id).bind(crate::mm::repository::ORG)
                .execute(&mut *tx).await.map_err(err)?;
            if linked.rows_affected() != 1 {
                return Err("The candidate or profile is already linked, or the profile is inactive".into());
            }
            sqlx::query("UPDATE mm_telegram_links SET consented_at = ?, consent_version = ? WHERE profile_id = ?")
                .bind(&now).bind(repo::CONSENT_VERSION).bind(profile_id).execute(&mut *tx).await.map_err(err)?;
            let key = format!("identity:{chat_id}:{now}");
            sqlx::query("INSERT INTO mm_activity (audience, profile_id, kind, dedupe_key, created_at, updated_at) VALUES ('candidate', ?, 'identity_linked', ?, ?, ?)")
                .bind(profile_id).bind(&key).bind(&now).bind(&now).execute(&mut *tx).await.map_err(err)?;
            sqlx::query("INSERT INTO mm_outbox (bot, profile_id, kind, text, next_attempt_at, created_at, dedupe_key) VALUES ('candidate', ?, 'identity_linked', ?, ?, ?, ?)")
                .bind(profile_id).bind(locale.pick("Your matchmaker linked your profile to this chat. Send /profile to view it.", "مشاور پروفایل شما را به این حساب متصل کرد. برای دیدن پروفایل: /profile"))
                .bind(&now).bind(&now).bind(&key).execute(&mut *tx).await.map_err(err)?;
            sqlx::query("DELETE FROM mm_telegram_state WHERE chat_id = ?").bind(chat_id).execute(&mut *tx).await.map_err(err)?;
            ("linked", profile_id.to_owned())
        }
        "new" => ("approved_new", chat_id.to_string()),
        "code" => ("code_required", chat_id.to_string()),
        _ => return Err("Unknown identity review action".into()),
    };
    sqlx::query("UPDATE mm_onboarding_sessions SET state = ?, updated_at = ?, candidate_profile_ids = '[]' WHERE chat_id = ?")
        .bind(next).bind(&now).bind(chat_id).execute(&mut *tx).await.map_err(err)?;
    if matches!(next, "approved_new" | "code_required") {
        sqlx::query("INSERT INTO mm_onboarding_notices (chat_id, decision, next_attempt_at) VALUES (?, ?, ?)")
            .bind(chat_id).bind(next).bind(&now).execute(&mut *tx).await.map_err(err)?;
    }
    sqlx::query("INSERT INTO mm_audit_log (org_id, actor, action, entity, entity_id, detail, at, staff_chat_id) VALUES (?, 'operator', 'resolve_identity_review', 'onboarding', ?, ?, ?, ?)")
        .bind(crate::mm::repository::ORG).bind(entity_id).bind(action).bind(&now).bind(staff_chat_id)
        .execute(&mut *tx).await.map_err(err)?;
    tx.commit().await.map_err(err)?;
    if let ("link", Some(profile_id)) = (action, profile_id) {
        crate::mm::invite::release(pool, profile_id).await?;
    }
    Ok(())
}

pub(super) async fn onboarding_callback(pool: &SqlitePool, chat_id: i64, username: Option<&str>, callback_id: &str, action: &str, message_id: Option<i64>, locale: Locale) -> R {
    let mut replies = vec![Reply::AnswerCallback { id: callback_id.into(), text: None }];
    let stale = || super::engine::stale_reply(chat_id, message_id, callback_id, render::StaleKind::Unlinked, locale);
    if action == "start" {
        replies.extend(start(pool, chat_id, chat_id, username, locale).await?);
        return Ok(replies);
    }
    if action == "cancel" {
        if !cancel_ownership(pool, chat_id).await? { return Ok(stale()); }
        replies.push(Reply::menu(chat_id, message_id, locale.pick("Identity check canceled. Send /start to begin again.", "بررسی هویت لغو شد. برای شروع دوباره بفرستید:\n/start"), vec![]));
        return Ok(replies);
    }
    if action == "phone:skip" {
        let ready: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM mm_onboarding_sessions WHERE chat_id=? AND state=\'contact\')")
            .bind(chat_id).fetch_one(pool).await.map_err(err)?;
        if !ready { return Ok(stale()); }
        replies.extend(onboarding_phone(pool, chat_id, username, None).await?);
        return Ok(replies);
    }
    let changed = if let Some(challenge) = action.strip_prefix("human:") {
        sqlx::query("UPDATE mm_onboarding_sessions SET state = 'consent', updated_at = ? WHERE chat_id = ? AND state = 'human' AND challenge = ?")
            .bind(repo::now_str()).bind(chat_id).bind(challenge).execute(pool).await.map_err(err)?
    } else if action == "consent:y" {
        sqlx::query("UPDATE mm_onboarding_sessions SET state = 'contact', keyboard_cleared = 1, updated_at = ? WHERE chat_id = ? AND state = 'consent'")
            .bind(repo::now_str()).bind(chat_id).execute(pool).await.map_err(err)?
    } else if action == "consent:n" {
        sqlx::query("DELETE FROM mm_onboarding_sessions WHERE chat_id = ? AND state = 'consent'")
            .bind(chat_id).execute(pool).await.map_err(err)?
    } else {
        return Ok(stale());
    };
    if changed.rows_affected() == 0 { return Ok(stale()); }
    replies.extend(onboarding_prompt(pool, chat_id).await?);
    Ok(replies)
}

async fn create_consented_draft(pool: &SqlitePool, chat_id: i64, user_id: i64, username: Option<&str>) -> R {
    let locale = onboarding_locale(pool, chat_id, None).await?;
    let profile_id = uuid::Uuid::new_v4().to_string();
    MmRepository::insert_profile_with_status(pool, &Profile::new(&profile_id), "draft").await.map_err(err)?;
    if let Err(e) = repo::create_link(pool, &profile_id, chat_id, user_id, username, locale).await {
        let _ = MmRepository::delete_profile(pool, &profile_id).await;
        return Err(format!("{e:?}"));
    }
    put(pool, chat_id, user_id, username, &profile_id, "collecting", locale, &nonce()).await?;
    repo::set_consent(pool, &profile_id).await.map_err(err)?;
    MmRepository::audit_as(pool, Actor::Candidate, "telegram_consent", "profile", &profile_id, Some(&format!("v{}", repo::CONSENT_VERSION))).await;
    MmRepository::audit_as(pool, Actor::Candidate, "registration_started", "profile", &profile_id, None).await;
    crate::runtime::metrics::inc_registration("started");
    let link = repo::link_by_chat(pool, chat_id).await.map_err(err)?.ok_or("Link not found")?;
    begin_wizard(pool, &link).await
}

/// Re-send whatever the person is waiting for, so a duplicate `/start` never loses their place.
pub async fn resume(pool: &SqlitePool, link: &Link) -> R {
    let Some(reg) = get(pool, link.chat_id).await? else {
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
        "awaiting_language" => {
            // Legacy rows: the language picker is gone, so continue to the human check in the stored language.
            set_state(pool, chat_id, "awaiting_challenge").await?;
            let challenge = reg.challenge.unwrap_or_else(nonce);
            Ok(vec![challenge_prompt(chat_id, loc, &challenge)])
        }
        "awaiting_challenge" => {
            let challenge = reg.challenge.unwrap_or_else(nonce);
            Ok(vec![challenge_prompt(chat_id, loc, &challenge)])
        }
        "awaiting_consent" => Ok(vec![consent_prompt(chat_id, loc)]),
        "collecting" => match repo::get_state(pool, chat_id).await.map_err(err)? {
            Some(st) if matches!(state_str(&st, "flow").as_deref(), Some("register" | "edit")) => {
                let regs = MmRepository::registry(pool).await.map_err(err)?;
                let wizard = Wizard::from_state(&st);
                match state_str(&st, "step").as_deref() {
                    Some("review") => review(pool, link, &regs, wizard, vec![]).await,
                    Some("review_sections") => return_to_review(pool, link, &regs, &st, vec![]).await,
                    Some("photo") => photo_step(pool, link, &regs, wizard, vec![]).await,
                    Some("menu") => section_menu(pool, link, &regs, vec![]).await,
                    _ => {
                        if let Some(options) = st["pending_date"]["candidates"].as_array() {
                            let mut keyboard = options.iter().enumerate().filter_map(|(index, option)|
                                Some(vec![button(option["label"].as_str()?, format!("reg:date:{index}"))])).collect::<super::types::Keyboard>();
                            keyboard.push(vec![button(loc.pick("None of these", "هیچ‌کدام"), "reg:date:none")]);
                            return Ok(vec![Reply::with_keyboard(chat_id, loc.pick("Which date did you mean?", "کدام تاریخ را وارد کردید؟"), keyboard)]);
                        }
                        if let Some(options) = st["pending_province"]["options"].as_array() {
                            let mut keyboard = options.iter().enumerate().filter_map(|(index, option)|
                                Some(vec![button(option.as_str()?, format!("reg:prov:{index}"))])).collect::<super::types::Keyboard>();
                            keyboard.push(vec![button(loc.pick("Save entered province", "ثبت استان واردشده"), "reg:prov:raw")]);
                            return Ok(vec![Reply::with_keyboard(chat_id, loc.pick("Did you mean one of these?", "منظورتان یکی از این‌ها بود؟"), keyboard)]);
                        }
                        if st["pending_city"].is_object() {
                            return Ok(vec![Reply::with_keyboard(chat_id, loc.pick("Change your saved province to the one you entered?", "استان ثبت‌شده به استان واردشده تغییر کند؟"),
                                vec![vec![button(loc.pick("Change province", "تغییر استان"), "reg:city:y"),
                                    button(loc.pick("Keep saved province", "حفظ استان ثبت‌شده"), "reg:city:n")]])]);
                        }
                        if let Some(reply) = super::engine::resume_child_editor(link, &regs, &st) {
                            return Ok(vec![reply]);
                        }
                        if st["paused"] == true {
                            return resume_paused(pool, link, &regs, st).await;
                        }
                        if let Some(def) = wizard.queue.first().and_then(|key| regs.get(key)) {
                            let mut reply = wizard_question(link, def, &wizard, &state_list(&st, "multi"), false);
                            if def.key == "birth_province" {
                                reply = add_button(reply, loc.pick("Use place of residence", "استفاده از محل سکونت"), "reg:likehome");
                            }
                            Ok(vec![reply])
                        } else {
                            ask_wizard(pool, link, &regs, wizard, vec![], None).await
                        }
                    }
                }
            }
            _ if super::candidate_jobs::used_template(pool, &link.profile_id).await? => continue_after_template(pool, link).await,
            _ => begin_wizard(pool, link).await,
        },
        _ => Ok(vec![Reply::text(chat_id, render::registration_closed_text(loc))]),
    }
}

// ------------------------------------------------------------------ buttons

/// Handles `reg:*` button presses.
pub async fn callback(pool: &SqlitePool, link: &Link, cb_id: &str, rest: &str, message_id: Option<i64>) -> R {
    let mut out: Vec<Reply> = vec![];
    let chat_id = link.chat_id;
    let loc = link.locale;
    let stale = || super::engine::stale_reply(chat_id, message_id, cb_id, render::StaleKind::Question, loc);
    let Some(reg) = get(pool, chat_id).await? else { return Ok(stale()) };
    if !ACTIVE_STATES.contains(&reg.state.as_str()) {
        return Ok(stale());
    }
    // Answering removes the keyboard from the message that was tapped.
    if let Some(mid) = message_id {
        out.push(Reply::EditMarkup { chat_id, message_id: mid, keyboard: None });
    }
    let result = async {
        if let Some(code) = rest.strip_prefix("lang:") {
            let Some(chosen) = Locale::parse(code) else {
                out = stale();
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
                out = stale();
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
                    out = stale();
                    return Ok(());
                }
                repo::set_consent(pool, &link.profile_id).await.map_err(err)?;
                MmRepository::audit_as(pool, Actor::Candidate, "telegram_consent", "profile", &link.profile_id, Some(&format!("v{}", repo::CONSENT_VERSION))).await;
                crate::mm::invite::release(pool, &link.profile_id).await.map_err(err)?;
                set_state(pool, chat_id, "collecting").await?;
                let fresh = Link { consented: true, ..link.clone() };
                out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: None });
                out.extend(begin_wizard(pool, &fresh).await?);
                return Ok(());
            }
            "consent:n" => {
                if reg.state != "awaiting_consent" {
                    out = stale();
                    return Ok(());
                }
                discard(pool, &reg.profile_id).await?;
                out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: None });
                out.push(Reply::remove_keyboard(chat_id, render::consent_declined_text(loc)));
                return Ok(());
            }
            "likehome" => {
                out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: None });
                out.extend(copy_residence_to_birth(pool, link).await?);
                return Ok(());
            }
            "photo:done" => {
                out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: None });
                let photos = MmRepository::photo_counts(pool).await.map_err(err)?;
                if photos.get(&link.profile_id).copied().unwrap_or(0) == 0 {
                    out.push(Reply::text(chat_id, render::registration_photo_needed_text(loc)));
                    return Ok(());
                }
                let regs = MmRepository::registry(pool).await.map_err(err)?;
                let st = repo::get_state(pool, chat_id).await.map_err(err)?.unwrap_or_else(|| json!({}));
                out.extend(review(pool, link, &regs, Wizard::from_state(&st), vec![]).await?);
                return Ok(());
            }
            _ if rest.starts_with("date:") => {
                out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: None });
                out.extend(pending_date_choice(pool, link, rest, message_id).await?);
                return Ok(());
            }
            _ if rest.starts_with("prov:") => {
                out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: None });
                out.extend(pending_province_choice(pool, link, rest, message_id).await?);
                return Ok(());
            }
            "city:y" | "city:n" => {
                out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: None });
                out.extend(pending_city_choice(pool, link, rest == "city:y", message_id).await?);
                return Ok(());
            }
            _ => {
                out = stale();
                return Ok(());
            }
        }
    }
    .await;
    result.map(|()| out)
}

// ------------------------------------------------------------------ the wizard

const SECTION_COUNT: usize = 6;

pub(crate) fn section_of(key: &str) -> usize {
    match key {
        "full_name" | "gender" | "date_of_birth" | "province" | "city" | "birth_province" | "birth_city"
        | "family_origin" | "telegram_username" | "phone" => 0,
        "height_cm" | "weight_kg" => 1,
        "marital_status" | "has_children" | "children" | "children_count" | "accepts_children" | "siblings_count"
        | "father_occupation" | "mother_occupation" => 2,
        "education" | "occupation" | "employment_status" | "financial_situation" => 3,
        "religion" | "religiosity" | "smoking" | "health_notes" | "lifestyle_notes" | "about" => 4,
        key if key.starts_with("partner_") => 5,
        _ => 0,
    }
}

pub(super) fn system_field(key: &str) -> bool {
    // `birthplace` is retired: the four location fields replace it.
    matches!(key, "profile_completed_at" | "telegram_phone" | "birthplace")
}

/// Whether a field should be asked right now, given the answers already stored. Derived fields are never asked.
pub(super) fn should_ask(profile: &Profile, key: &str) -> bool {
    match key {
        "children" => matches!(profile.get("has_children"), Some(Value::Bool(true)))
            || matches!(profile.get("children"), Some(Value::Records(rows)) if !rows.is_empty()),
        "occupation" => !matches!(
            profile.get("employment_status"),
            Some(Value::Text(t)) if matches!(t.as_str(), "unemployed" | "student" | "not_applicable")
        ),
        "partner_accepts_children" => matches!(profile.get("has_children"), Some(Value::Bool(true))),
        // The combined range questions fill both ends.
        "partner_age_max" | "partner_height_max" => false,
        _ => true,
    }
}

fn section_order(section: usize, key: &str) -> usize {
    match section {
        0 => match key {
            "full_name" => 0,
            "gender" => 1,
            "date_of_birth" => 2,
            "province" => 3,
            "city" => 4,
            "birth_province" => 5,
            "birth_city" => 6,
            "family_origin" => 7,
            "telegram_username" => 8,
            "phone" => 9,
            _ => 10,
        },
        3 => match key {
            "education" => 0,
            "employment_status" => 1,
            "occupation" => 2,
            "financial_situation" => 3,
            _ => 4,
        },
        _ => 0,
    }
}

/// Build the six sections in registry order. `for_edit` keeps fields that are already filled so a section can be
/// reopened and changed; the registration wizard only asks what is still missing.
fn build_sections(profile: &Profile, reg: &FieldRegistry, for_edit: bool) -> Vec<Vec<String>> {
    let mut sections = vec![vec![]; SECTION_COUNT];
    for def in reg.defs() {
        if !editable(def) || def.derived || system_field(&def.key) {
            continue;
        }
        if !for_edit && profile.get(&def.key).is_some() {
            continue;
        }
        sections[section_of(&def.key)].push(def.key.clone());
    }
    for (index, section) in sections.iter_mut().enumerate() {
        section.sort_by_key(|key| section_order(index, key));
    }
    sections
}

#[derive(Debug, Clone)]
struct Wizard {
    flow: String,
    sections: Vec<Vec<String>>,
    section: usize,
    queue: Vec<String>,
    rev: String,
}

pub(super) fn template_targets(profile: &Profile, reg: &FieldRegistry) -> Vec<String> {
    build_sections(profile, reg, false).into_iter().flatten()
        .filter(|key| should_ask(profile, key) && crate::ai::service::llm_eligible(reg, key))
        .collect()
}

impl Wizard {
    fn from_state(st: &Json) -> Wizard {
        let flow = state_str(st, "flow").unwrap_or_else(|| "register".to_string());
        let sections = match st.get("sections").and_then(|v| v.as_array()) {
            Some(list) => list
                .iter()
                .map(|section| {
                    section
                        .as_array()
                        .map(|items| items.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                        .unwrap_or_default()
                })
                .collect(),
            None => vec![state_list(st, "queue")],
        };
        let section = st.get("section").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let rev = state_str(st, "rev").unwrap_or_else(nonce);
        Wizard { flow, sections, section, queue: state_list(st, "queue"), rev }
    }

    fn state(&self) -> Json {
        json!({
            "flow": self.flow,
            "section": self.section,
            "sections": self.sections,
            "queue": self.queue,
            "current": self.queue.first(),
            "multi": [],
            "rev": self.rev,
        })
    }
}

fn prefill_username(profile: &mut Profile, link: &Link) {
    if profile.get("telegram_username").is_none() {
        if let Some(username) = link.username.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
            profile.set("telegram_username", Value::Text(username.to_string()), Provenance::User);
        }
    }
}

fn with_note(reply: Reply, note: Option<String>) -> Reply {
    let Some(note) = note else { return reply };
    match reply {
        Reply::Send { chat_id, text, keyboard } => Reply::Send { chat_id, text: format!("{note}\n{text}"), keyboard },
        other => other,
    }
}

fn add_button(reply: Reply, text: &str, data: &str) -> Reply {
    match reply {
        Reply::Send { chat_id, text: body, keyboard } => {
            let mut kb = keyboard.unwrap_or_default();
            kb.push(vec![button(text.to_string(), data.to_string())]);
            Reply::Send { chat_id, text: body, keyboard: Some(kb) }
        }
        other => other,
    }
}

pub(super) async fn begin_wizard(pool: &SqlitePool, link: &Link) -> R {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let mut p = MmRepository::get_profile(pool, &link.profile_id).await.map_err(err)?.ok_or("Profile not found")?;
    prefill_username(&mut p.profile, link);
    MmRepository::update_profile_data(pool, &p.profile).await.map_err(super::engine::save_error)?;
    let sections = build_sections(&p.profile, &reg, false);
    let queue = sections.first().cloned().unwrap_or_default();
    let wizard = Wizard { flow: "register".into(), sections, section: 0, queue, rev: nonce() };
    let welcome = Reply::text(link.chat_id, render::registration_welcome_text(link.locale));
    ask_wizard(pool, link, &reg, wizard, vec![welcome, Reply::text(link.chat_id, render::profile_template_text(link.locale))], None).await
}

/// Continue the registration wizard after a pasted template filled some answers. The sections skip every field
/// that is already stored, so the person is asked only what is still missing.
pub(super) async fn continue_after_template(pool: &SqlitePool, link: &Link) -> R {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let p = MmRepository::get_profile(pool, &link.profile_id).await.map_err(err)?.ok_or("Profile not found")?;
    let report = p.profile.completion_report(&reg, &Default::default());
    let mut required: std::collections::HashSet<_> = report.issues.iter().filter_map(|issue| match issue.field.as_str() {
        field if field == "photos" || field.starts_with("big5_") => None,
        "age" => Some("date_of_birth"),
        "children_count" => Some("has_children"),
        field => Some(field),
    }).collect();
    if p.profile.get("has_children").is_none() && reg.get("children").is_some_and(|field| field.required) {
        required.insert("children");
    }
    let sections: Vec<Vec<String>> = build_sections(&p.profile, &reg, false).into_iter()
        .map(|section| section.into_iter().filter(|key| required.contains(key.as_str()) && p.profile.get(key).is_none()).collect())
        .filter(|section: &Vec<String>| !section.is_empty()).collect();
    let queue = sections.first().cloned().unwrap_or_default();
    let wizard = Wizard { flow: "register".into(), sections, section: 0, queue, rev: nonce() };
    ask_wizard(pool, link, &reg, wizard, vec![], None).await
}

fn applicable_fields(profile: &Profile, section: &[String]) -> Vec<String> {
    section.iter().filter(|k| should_ask(profile, k)).cloned().collect()
}

/// Continue the wizard from wherever it is: trim fields that no longer apply, move across sections, and ask the
/// next question. When every section is done it asks for a photo (if there is none) and then shows the review gate.
async fn ask_wizard(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, mut wizard: Wizard, mut out: Vec<Reply>, note: Option<String>) -> R {
    let mut p = MmRepository::get_profile(pool, &link.profile_id).await.map_err(err)?.ok_or("Profile not found")?;
    loop {
        while let Some(first) = wizard.queue.first().cloned() {
            if should_ask(&p.profile, &first) {
                break;
            }
            wizard.queue.remove(0);
        }
        if !wizard.queue.is_empty() {
            break;
        }
        let mut next = wizard.section + 1;
        while next < wizard.sections.len() {
            if !wizard.sections[next].is_empty() {
                wizard.section = next;
                wizard.queue = wizard.sections[next].clone();
                break;
            }
            next += 1;
        }
        if next >= wizard.sections.len() {
            // A registration still collecting its draft must always end at the review gate, never at the edit
            // menu: finishing the last field of an edit flow during registration is still a registration.
            let draft_collecting = collecting(pool, link.chat_id).await?
                && MmRepository::get_profile(pool, &link.profile_id)
                    .await
                    .map_err(err)?
                    .map_or(false, |p| p.status == "draft");
            return if wizard.flow == "register" || draft_collecting {
                let photos = MmRepository::photo_counts(pool).await.map_err(err)?;
                if photos.get(&link.profile_id).copied().unwrap_or(0) == 0 {
                    photo_step(pool, link, reg, wizard, out).await
                } else {
                    review(pool, link, reg, wizard, out).await
                }
            } else {
                section_menu(pool, link, reg, out).await
            };
        }
    }
    let key = wizard.queue.first().cloned().ok_or("empty queue")?;
    let def = reg.get(&key).ok_or("field missing")?.clone();
    // A fresh revision makes every button from an earlier question stale.
    wizard.rev = nonce();
    repo::set_state(pool, link.chat_id, &wizard.state()).await.map_err(err)?;

    if key == "children" {
        if let Some(replies) = maybe_start_children(pool, link, reg, &wizard.flow, &wizard.queue).await? {
            out.extend(replies);
            return Ok(out);
        }
    }

    let applicable = applicable_fields(&p.profile, wizard.sections.get(wizard.section).map(Vec::as_slice).unwrap_or_default());
    let skip_all = wizard.section == 5 && applicable.first().map(|k| k == &key).unwrap_or(false);
    let reply = wizard_question(link, &def, &wizard, &[], skip_all);
    let reply = if key == "birth_province" {
        add_button(reply, link.locale.pick("Use place of residence", "استفاده از محل سکونت"), "reg:likehome")
    } else {
        reply
    };
    out.push(with_note(reply, note));
    Ok(out)
}

/// Move to the next question. Called by the shared `edit:` callback handling, free text, and child records.
pub async fn advance(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, st: &Json, out: Vec<Reply>) -> R {
    advance_with_note(pool, link, reg, st, out, None).await
}

pub async fn advance_with_note(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, st: &Json, out: Vec<Reply>, note: Option<String>) -> R {
    let mut wizard = Wizard::from_state(st);
    if !wizard.queue.is_empty() {
        wizard.queue.remove(0);
    }
    ask_wizard(pool, link, reg, wizard, out, note).await
}

/// Go back one question, within the section or into the previous one. Answers stay stored.
pub async fn back(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, st: &Json, out: Vec<Reply>) -> R {
    let mut wizard = Wizard::from_state(st);
    let current = wizard.queue.first().cloned();
    let position = current.as_ref().and_then(|key| wizard.sections.get(wizard.section).and_then(|s| s.iter().position(|k| k == key)));
    if let Some(position) = position {
        if position > 0 {
            wizard.queue = wizard.sections[wizard.section][position - 1..].to_vec();
        } else if wizard.section > 0 {
            let mut prev = wizard.section - 1;
            loop {
                if !wizard.sections[prev].is_empty() {
                    wizard.section = prev;
                    wizard.queue = wizard.sections[prev].clone();
                    break;
                }
                if prev == 0 {
                    break;
                }
                prev -= 1;
            }
        }
    }
    ask_wizard(pool, link, reg, wizard, out, None).await
}

/// Skip the rest of the current section (the partner-preferences section's "not important" path).
pub async fn skip_section(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, st: &Json, out: Vec<Reply>) -> R {
    let mut wizard = Wizard::from_state(st);
    wizard.queue.clear();
    ask_wizard(pool, link, reg, wizard, out, None).await
}

fn normalize_range(text: &str) -> String {
    super::engine::normalize_digits(text)
        .replace("تا", " ")
        .replace(['-', '–', '—', '٫', ','], " ")
}

fn parse_range(text: &str) -> Option<(f64, f64)> {
    let nums: Vec<f64> = normalize_range(text).split_whitespace().filter_map(|p| p.parse::<f64>().ok()).collect();
    if nums.len() != 2 || !nums.iter().all(|n| n.is_finite()) {
        return None;
    }
    Some((nums[0].min(nums[1]), nums[0].max(nums[1])))
}

/// A free-text answer to the current question.
pub async fn text(pool: &SqlitePool, link: &Link, st: Json, text: &str) -> R {
    let loc = link.locale;
    if text.trim() == render::exit_wizard_button(loc) {
        repo::clear_state(pool, link.chat_id).await.map_err(err)?;
        let mut out = vec![Reply::text(link.chat_id, render::wizard_paused_text(loc))];
        out.extend(super::home::open(pool, link, None).await?);
        return Ok(out);
    }
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let Some(key) = state_str(&st, "current") else { return begin_wizard(pool, link).await };
    let Some(def) = reg.get(&key).cloned() else { return begin_wizard(pool, link).await };

    match key.as_str() {
        "date_of_birth" => return handle_date(pool, link, &reg, &st, &def, text).await,
        "province" | "birth_province" => return handle_province(pool, link, &reg, &st, &def, text).await,
        "city" | "birth_city" => return handle_city(pool, link, &reg, &st, &def, text).await,
        "partner_age_min" | "partner_height_min" => return handle_range(pool, link, &reg, &st, &def, text).await,
        "phone" => {
            let Some(phone) = super::engine::typed_phone(text) else {
                return reprompt_invalid(pool, link, &reg, &st, &def, render::phone_invalid_text(loc)).await;
            };
            return save_and_advance(pool, link, &reg, &st, &key, Value::Text(phone), Some(text.to_string())).await;
        }
        _ => {}
    }

    let Some(value) = parse_typed(&def, text) else {
        let message = invalid_answer(&def, loc);
        return reprompt_invalid(pool, link, &reg, &st, &def, message).await;
    };
    save_and_advance(pool, link, &reg, &st, &key, value, Some(text.to_string())).await
}

fn wizard_question(link: &Link, def: &matchmaking_core::FieldDef, wizard: &Wizard, selected: &[String], skip_all: bool) -> Reply {
    let loc = link.locale;
    let fields = wizard.sections.get(wizard.section).map(Vec::as_slice).unwrap_or_default();
    let index = fields.iter().position(|key| key == &def.key).unwrap_or(0);
    let header = format!("<b>{}</b> · {}", render::esc(render::section_title(loc, wizard.section)),
        position(loc, "Question", "پرسش", index + 1, fields.len().max(1)));
    ask_field_opts(link.chat_id, loc, def, selected, true, Some(header), skip_all, Some(&wizard.rev))
}

pub(super) async fn reprompt_invalid(pool: &SqlitePool, link: &Link, _reg: &FieldRegistry, st: &Json, def: &matchmaking_core::FieldDef, message: String) -> R {
    let loc = link.locale;
    let wizard = Wizard::from_state(st);
    let p = MmRepository::get_profile(pool, &link.profile_id).await.map_err(err)?.ok_or("Profile not found")?;
    let applicable = applicable_fields(&p.profile, wizard.sections.get(wizard.section).map(Vec::as_slice).unwrap_or_default());
    let skip_all = wizard.section == 5 && applicable.first().map(|k| k == &def.key).unwrap_or(false);
    Ok(vec![
        Reply::text(link.chat_id, message),
        wizard_question(link, def, &wizard, &state_list(st, "multi"), skip_all),
    ])
}

pub(super) fn invalid_answer(def: &matchmaking_core::FieldDef, loc: Locale) -> String {
    use matchmaking_core::FieldKind;
    match &def.kind {
        FieldKind::Number => loc.pick("Enter a number, for example 30.", "یک عدد، مثلاً ۳۰، وارد کنید."),
        FieldKind::Bool | FieldKind::Choice(_) | FieldKind::MultiChoice(_) => loc.pick("Select an answer from the buttons below.", "پاسخ را از دکمه‌های زیر انتخاب کنید."),
        _ => loc.pick("Enter your answer using the format shown below.", "پاسخ را طبق نمونه زیر وارد کنید."),
    }.to_string()
}

pub(super) async fn resume_paused(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, mut state: Json) -> R {
    let mut wizard = Wizard::from_state(&state);
    wizard.rev = nonce();
    state["paused"] = Json::Null;
    state["rev"] = json!(wizard.rev);
    match state_str(&state, "step").as_deref() {
        Some("review") => review(pool, link, reg, wizard, vec![]).await,
        Some("review_sections") => review_sections(pool, link, state, vec![]).await,
        _ => {
            let reply = super::engine::resume_child_editor(link, reg, &state).or_else(||
                wizard.queue.first().and_then(|key| reg.get(key))
                    .map(|def| wizard_question(link, def, &wizard, &state_list(&state, "multi"), false)));
            if let Some(reply) = reply {
                repo::set_state(pool, link.chat_id, &state).await.map_err(err)?;
                Ok(vec![reply])
            } else {
                ask_wizard(pool, link, reg, wizard, vec![], None).await
            }
        }
    }
}

async fn save_and_advance(
    pool: &SqlitePool,
    link: &Link,
    reg: &FieldRegistry,
    st: &Json,
    key: &str,
    value: Value,
    raw: Option<String>,
) -> R {
    match save_answer_as(pool, link, reg, key, value, Actor::Candidate, raw).await? {
        super::engine::SaveOutcome::Saved => advance_with_note(pool, link, reg, st, vec![], None).await,
        super::engine::SaveOutcome::Refused(msg) => advance_with_note(pool, link, reg, st, vec![Reply::text(link.chat_id, msg)], None).await,
        super::engine::SaveOutcome::Invalid(msg) => {
            let def = reg.get(key).cloned().ok_or("field missing")?;
            let message = format!("{} {}", link.locale.pick("That does not look right:", "این درست به نظر نمی‌رسد:"), render::esc(&msg));
            reprompt_invalid(pool, link, reg, st, &def, message).await
        }
    }
}

async fn handle_date(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, st: &Json, def: &matchmaking_core::FieldDef, text: &str) -> R {
    let loc = link.locale;
    match matchmaking_core::jalaali::parse_date(text) {
        matchmaking_core::jalaali::DateParse::Single(c) => {
            save_and_advance(pool, link, reg, st, "date_of_birth", Value::Text(c.iso), Some(text.to_string())).await
        }
        matchmaking_core::jalaali::DateParse::Ambiguous(list) => {
            let mut st2 = st.clone();
            st2["pending_date"] = json!({
                "raw": text,
                "candidates": list.iter().map(|c| json!({"iso": c.iso, "label": format!("{} · {}", c.jalali, c.gregorian)})).collect::<Vec<_>>(),
            });
            repo::set_state(pool, link.chat_id, &st2).await.map_err(err)?;
            let mut kb: super::types::Keyboard = list
                .iter()
                .enumerate()
                .map(|(i, c)| vec![button(format!("{} · {}", c.jalali, c.gregorian), format!("reg:date:{i}"))])
                .collect();
            kb.push(vec![button(loc.pick("None of these", "هیچ‌کدام"), "reg:date:none")]);
            Ok(vec![Reply::with_keyboard(
                link.chat_id,
                loc.pick("Which date did you mean?", "کدام تاریخ را وارد کردید؟"),
                kb,
            )])
        }
        matchmaking_core::jalaali::DateParse::Invalid => {
            reprompt_invalid(pool, link, reg, st, def, render::date_invalid_text(loc)).await
        }
    }
}

fn stale_question_menu(chat_id: i64, message_id: Option<i64>, loc: Locale) -> Reply {
    let (_, text, keyboard) = render::stale(render::StaleKind::Question, loc);
    Reply::menu(chat_id, message_id, text, keyboard)
}

async fn pending_date_choice(pool: &SqlitePool, link: &Link, rest: &str, message_id: Option<i64>) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    let Some(st) = repo::get_state(pool, chat_id).await.map_err(err)? else { return Ok(vec![]) };
    let Some(pending) = st.get("pending_date") else { return Ok(vec![stale_question_menu(chat_id, message_id, loc)]) };
    let raw = pending.get("raw").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let candidates = pending.get("candidates").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let Some(choice) = rest.strip_prefix("date:") else { return Ok(vec![]) };
    if choice == "none" {
        let reg = MmRepository::registry(pool).await.map_err(err)?;
        let def = reg.get("date_of_birth").cloned().ok_or("field missing")?;
        return reprompt_invalid(pool, link, &reg, &st, &def, render::date_invalid_text(loc)).await;
    }
    let Some(index) = choice.parse::<usize>().ok().filter(|i| *i < candidates.len()) else {
        return Ok(vec![stale_question_menu(chat_id, message_id, loc)]);
    };
    let iso = candidates[index].get("iso").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let mut st2 = st.clone();
    if let Some(obj) = st2.as_object_mut() {
        obj.remove("pending_date");
    }
    repo::set_state(pool, chat_id, &st2).await.map_err(err)?;
    save_and_advance(pool, link, &reg, &st2, "date_of_birth", Value::Text(iso), Some(raw)).await
}

async fn handle_province(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, st: &Json, def: &matchmaking_core::FieldDef, text: &str) -> R {
    let loc = link.locale;
    if let Some(canonical) = matchmaking_core::provinces::match_province(text) {
        return save_and_advance(pool, link, reg, st, &def.key, Value::Text(canonical.to_string()), Some(text.to_string())).await;
    }
    let suggestions = matchmaking_core::provinces::suggest_provinces(text, 2);
    if suggestions.is_empty() {
        return reprompt_invalid(pool, link, reg, st, def, loc.pick("I could not find that province.", "این استان را پیدا نکردم.").to_string()).await;
    }
    let mut st2 = st.clone();
    st2["pending_province"] = json!({
        "key": def.key,
        "raw": text,
        "options": suggestions,
    });
    repo::set_state(pool, link.chat_id, &st2).await.map_err(err)?;
    let mut kb: super::types::Keyboard = suggestions.iter().enumerate().map(|(i, p)| vec![button(*p, format!("reg:prov:{i}"))]).collect();
    kb.push(vec![button(loc.pick("Save entered province", "ثبت استان واردشده"), "reg:prov:raw")]);
    Ok(vec![Reply::with_keyboard(
        link.chat_id,
        loc.pick("Did you mean one of these?", "منظورتان یکی از این‌ها بود؟"),
        kb,
    )])
}

async fn pending_province_choice(pool: &SqlitePool, link: &Link, rest: &str, message_id: Option<i64>) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    let Some(st) = repo::get_state(pool, chat_id).await.map_err(err)? else { return Ok(vec![]) };
    let Some(pending) = st.get("pending_province") else { return Ok(vec![stale_question_menu(chat_id, message_id, loc)]) };
    let key = pending.get("key").and_then(|v| v.as_str()).unwrap_or("province").to_string();
    let raw = pending.get("raw").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let options: Vec<String> = pending.get("options").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    let choice = rest.strip_prefix("prov:").unwrap_or("");
    let value = if choice == "raw" {
        raw.clone()
    } else {
        let Some(index) = choice.parse::<usize>().ok().filter(|i| *i < options.len()) else {
            return Ok(vec![stale_question_menu(chat_id, message_id, loc)]);
        };
        options[index].clone()
    };
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let mut st2 = st.clone();
    if let Some(obj) = st2.as_object_mut() {
        obj.remove("pending_province");
    }
    repo::set_state(pool, chat_id, &st2).await.map_err(err)?;
    save_and_advance(pool, link, &reg, &st2, &key, Value::Text(value), Some(raw)).await
}

fn split_place(text: &str) -> Option<(String, String)> {
    for sep in ['،', ','] {
        if let Some((a, b)) = text.split_once(sep) {
            let a = a.trim();
            let b = b.trim();
            if !a.is_empty() && !b.is_empty() {
                return Some((a.to_string(), b.to_string()));
            }
        }
    }
    None
}

async fn handle_city(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, st: &Json, def: &matchmaking_core::FieldDef, text: &str) -> R {
    let loc = link.locale;
    let province_key = if def.key == "birth_city" { "birth_province" } else { "province" };
    if let Some((first, second)) = split_place(text) {
        if let Some(province) = matchmaking_core::provinces::match_province(&first) {
            let p = MmRepository::get_profile(pool, &link.profile_id).await.map_err(err)?.ok_or("Profile not found")?;
            let existing = match p.profile.get(province_key) {
                Some(Value::Text(t)) => Some(t.clone()),
                _ => None,
            };
            if let Some(existing) = existing.filter(|e| e != province) {
                let mut st2 = st.clone();
                st2["pending_city"] = json!({"city_key": def.key, "province_key": province_key, "province": province, "city": second, "raw": text, "existing": existing});
                repo::set_state(pool, link.chat_id, &st2).await.map_err(err)?;
                let message = match loc {
                    Locale::En => format!("You entered the province {} but your province is already {}. Should I change it?", province, existing),
                    Locale::Fa => format!("استان {} را نوشتید اما استان ثبت‌شده شما {} است. تغییر بدهم؟", province, existing),
                };
                return Ok(vec![Reply::with_keyboard(
                    link.chat_id,
                    message,
                    vec![vec![
                        button(loc.pick("Change province", "تغییر استان"), "reg:city:y"),
                        button(loc.pick("Keep saved province", "حفظ استان ثبت‌شده"), "reg:city:n"),
                    ]],
                )]);
            }
            return save_place(pool, link, reg, st, province_key, &def.key, province, &second, text).await;
        }
    }
    save_and_advance(pool, link, reg, st, &def.key, Value::Text(text.to_string()), Some(text.to_string())).await
}

async fn save_place(
    pool: &SqlitePool,
    link: &Link,
    reg: &FieldRegistry,
    st: &Json,
    province_key: &str,
    city_key: &str,
    province: &str,
    city: &str,
    raw: &str,
) -> R {
    let _ = save_answer_as(pool, link, reg, province_key, Value::Text(province.to_string()), Actor::Candidate, Some(raw.to_string())).await?;
    save_and_advance(pool, link, reg, st, city_key, Value::Text(city.to_string()), Some(raw.to_string())).await
}

async fn pending_city_choice(pool: &SqlitePool, link: &Link, accept: bool, message_id: Option<i64>) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    let Some(st) = repo::get_state(pool, chat_id).await.map_err(err)? else { return Ok(vec![]) };
    let Some(pending) = st.get("pending_city") else { return Ok(vec![stale_question_menu(chat_id, message_id, loc)]) };
    let city_key = pending.get("city_key").and_then(|v| v.as_str()).unwrap_or("city").to_string();
    let province_key = pending.get("province_key").and_then(|v| v.as_str()).unwrap_or("province").to_string();
    let province = pending.get("province").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let city = pending.get("city").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let raw = pending.get("raw").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let mut st2 = st.clone();
    if let Some(obj) = st2.as_object_mut() {
        obj.remove("pending_city");
    }
    repo::set_state(pool, chat_id, &st2).await.map_err(err)?;
    if accept {
        save_place(pool, link, &reg, &st2, &province_key, &city_key, &province, &city, &raw).await
    } else {
        save_and_advance(pool, link, &reg, &st2, &city_key, Value::Text(city), Some(raw)).await
    }
}

async fn handle_range(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, st: &Json, def: &matchmaking_core::FieldDef, text: &str) -> R {
    let loc = link.locale;
    let Some((min, max)) = parse_range(text) else {
        return reprompt_invalid(pool, link, reg, st, def, loc.pick("Send a range like 25 to 32.", "یک بازه مثل ۲۵ تا ۳۲ بفرستید.").to_string()).await;
    };
    let max_key = if def.key == "partner_age_min" {
        "partner_age_max"
    } else {
        "partner_height_max"
    };
    let _ = save_answer_as(pool, link, reg, &def.key, Value::Num(min), Actor::Candidate, Some(text.to_string())).await?;
    let _ = save_answer_as(pool, link, reg, max_key, Value::Num(max), Actor::Candidate, Some(text.to_string())).await?;
    advance_with_note(pool, link, reg, st, vec![], None).await
}

async fn copy_residence_to_birth(pool: &SqlitePool, link: &Link) -> R {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let mut p = MmRepository::get_profile(pool, &link.profile_id).await.map_err(err)?.ok_or("Profile not found")?;
    let province = match p.profile.get("province") { Some(Value::Text(t)) => t.clone(), _ => String::new() };
    let city = match p.profile.get("city") { Some(Value::Text(t)) => t.clone(), _ => String::new() };
    if province.is_empty() || city.is_empty() {
        return Ok(vec![Reply::text(link.chat_id, link.locale.pick("Your place of residence isn’t saved. Add it in your profile, then try again.", "محل سکونت شما ثبت نشده است. آن را در پروفایل وارد کنید و دوباره تلاش کنید."))]);
    }
    p.profile.set("birth_province", Value::Text(province), Provenance::User);
    p.profile.set("birth_city", Value::Text(city), Provenance::User);
    MmRepository::update_profile_data(pool, &p.profile).await.map_err(|error|
        super::engine::field_save_error(link.locale.pick("place of birth", "محل تولد"), error))?;
    let st = repo::get_state(pool, link.chat_id).await.map_err(err)?.unwrap_or_else(|| json!({}));
    // Both birth questions are answered now, so drop them from the queue rather than asking them again.
    let mut wizard = Wizard::from_state(&st);
    wizard.queue.retain(|key| key != "birth_province" && key != "birth_city");
    ask_wizard(pool, link, &reg, wizard, vec![], None).await
}

/// The required photo step. It cannot be skipped; Continue appears once there is a photo.
async fn photo_step(pool: &SqlitePool, link: &Link, _reg: &FieldRegistry, mut wizard: Wizard, mut out: Vec<Reply>) -> R {
    let photos = MmRepository::photo_counts(pool).await.map_err(err)?;
    let count = photos.get(&link.profile_id).copied().unwrap_or(0);
    wizard.rev = nonce();
    let mut state = wizard.state();
    state["step"] = json!("photo");
    repo::set_state(pool, link.chat_id, &state).await.map_err(err)?;
    let kb = if count > 0 {
        vec![vec![button(render::registration_photo_continue_button(link.locale), "reg:photo:done")]]
    } else {
        vec![]
    };
    out.push(Reply::with_keyboard(link.chat_id, render::registration_photo_prompt(link.locale, count > 0), kb));
    Ok(out)
}

/// The review gate: a grouped summary, one edit button per section, and an explicit confirm. Completion is only
/// reachable through the confirm button (or the crash-repair sweep after it was pressed).
async fn review(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, mut wizard: Wizard, mut out: Vec<Reply>) -> R {
    let loc = link.locale;
    wizard.rev = nonce();
    let p = MmRepository::get_profile(pool, &link.profile_id).await.map_err(err)?.ok_or("Profile not found")?;
    let ctx = completion_ctx(pool, &link.profile_id).await?;
    let report = p.profile.completion_report(reg, &ctx);
    let mut text = String::from(render::review_text(loc));
    if super::candidate_jobs::used_template(pool, &link.profile_id).await? {
        text.push_str(render::template_review_notice(loc));
    }
    for (index, fields) in wizard.sections.iter().enumerate() {
        if fields.is_empty() {
            continue;
        }
        text.push_str(&format!("\n<b>{}</b>\n", render::esc(render::section_title(loc, index))));
        let mut any = false;
        for key in fields {
            let Some(def) = reg.get(key) else { continue };
            if !should_ask(&p.profile, key) {
                continue;
            }
            if let Some(entry) = p.profile.fields.get(key) {
                if let Some(shown) = display_entry_in(reg, key, entry, loc) {
                    text.push_str(&format!("• {}: {}\n", render::esc(def.label_for(loc)), render::user_text(loc, &shown)));
                    any = true;
                    continue;
                }
                if let Some(Value::Records(rows)) = p.profile.get(key) {
                    for (row_index, row) in rows.iter().enumerate() {
                        let parts: Vec<String> = match &def.kind {
                            matchmaking_core::FieldKind::Records(subs) => subs
                                .iter()
                                .filter_map(|sub| row.get(&sub.key).and_then(|v| display_value_in(reg, &sub.key, v, loc)))
                                .collect(),
                            _ => vec![],
                        };
                        let label = match loc {
                            Locale::En => format!("Child {}", row_index + 1),
                            Locale::Fa => format!("فرزند {}", super::engine::normalize_digits(&(row_index + 1).to_string())),
                        };
                        text.push_str(&format!("• {}: {}\n", label, render::user_text(loc, &parts.join(loc.pick(", ", "، ")))));
                        any = true;
                    }
                }
            }
        }
        if !any {
            text.push_str(&format!("• {}\n", loc.pick("not set", "تنظیم نشده")));
        }
    }
    let count = ctx.photo_count;
    text.push_str(&format!("\n• {}: {}\n", loc.pick("Photos", "عکس‌ها"), super::engine::normalize_digits(&count.to_string())));
    if !report.is_complete() {
        text.push_str(&render::completion_issue_list(&report, reg, loc));
    }
    let kb = vec![
        vec![super::types::primary(render::review_confirm_button(loc), format!("edit:{}:finish", wizard.rev))],
        vec![button(render::review_edit_button(loc), format!("edit:{}:sections", wizard.rev)),
            button(render::exit_wizard_button(loc), format!("edit:{}:exit", wizard.rev))],
    ];
    let mut state = wizard.state();
    state["step"] = json!("review");
    repo::set_state(pool, link.chat_id, &state).await.map_err(err)?;
    out.push(Reply::with_keyboard(link.chat_id, text, kb));
    Ok(out)
}

/// The `/edit` section picker. Only six buttons, never the whole registry.
pub(super) async fn section_menu(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, mut out: Vec<Reply>) -> R {
    let loc = link.locale;
    let p = MmRepository::get_profile(pool, &link.profile_id).await.map_err(err)?.ok_or("Profile not found")?;
    let sections = build_sections(&p.profile, reg, true);
    let mut kb: super::types::Keyboard = vec![];
    for (index, fields) in sections.iter().enumerate() {
        if fields.is_empty() {
            continue;
        }
        kb.push(vec![button(render::section_title(loc, index), format!("edit:sec:{index}"))]);
    }
    let state = json!({"flow": "edit", "step": "menu", "section": 0, "sections": sections, "queue": [], "multi": []});
    repo::set_state(pool, link.chat_id, &state).await.map_err(err)?;
    out.push(Reply::with_keyboard(
        link.chat_id,
        loc.pick("Which section would you like to edit?", "کدام بخش را می‌خواهید ویرایش کنید؟"),
        kb,
    ));
    Ok(out)
}

pub(super) async fn review_sections(pool: &SqlitePool, link: &Link, mut state: Json, mut out: Vec<Reply>) -> R {
    let mut wizard = Wizard::from_state(&state);
    wizard.rev = nonce();
    state["rev"] = json!(wizard.rev);
    state["step"] = json!("review_sections");
    repo::set_state(pool, link.chat_id, &state).await.map_err(err)?;
    let loc = link.locale;
    let mut keyboard: super::types::Keyboard = wizard.sections.iter().enumerate().filter(|(_, fields)| !fields.is_empty())
        .map(|(index, _)| vec![button(render::section_title(loc, index), format!("edit:{}:sec:{index}", wizard.rev))]).collect();
    keyboard.push(vec![button(render::back_button(loc), format!("edit:{}:back", wizard.rev)),
        button(render::exit_wizard_button(loc), format!("edit:{}:exit", wizard.rev))]);
    out.push(Reply::with_keyboard(link.chat_id, loc.pick("Choose a section to edit.", "بخشی را برای ویرایش انتخاب کنید."), keyboard));
    Ok(out)
}

pub(super) async fn return_to_review(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, state: &Json, out: Vec<Reply>) -> R {
    review(pool, link, reg, Wizard::from_state(state), out).await
}

/// Open one section from the review screen or the `/edit` picker.
pub async fn open_section(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, st: &Json, index: usize, out: Vec<Reply>) -> R {
    let mut wizard = Wizard::from_state(st);
    if index >= wizard.sections.len() || wizard.sections[index].is_empty() {
        return section_menu(pool, link, reg, out).await;
    }
    wizard.section = index;
    wizard.queue = wizard.sections[index].clone();
    ask_wizard(pool, link, reg, wizard, out, None).await
}

/// Jump to the first missing question, keeping the wizard state so the person can finish.
async fn jump_to(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, mut wizard: Wizard, key: String, out: Vec<Reply>, note: String) -> R {
    if let Some(index) = wizard.sections.iter().position(|s| s.contains(&key)) {
        wizard.section = index;
        let position = wizard.sections[index].iter().position(|k| *k == key).unwrap_or(0);
        wizard.queue = wizard.sections[index][position..].to_vec();
    }
    ask_wizard(pool, link, reg, wizard, out, Some(note)).await
}

/// Confirm the review screen and finish. An incomplete profile jumps to the first missing question and keeps the
/// state; a complete one is stamped `confirmed` first so a crash is repaired by the sweep.
pub async fn confirm(pool: &SqlitePool, link: &Link, st: &Json, mut out: Vec<Reply>) -> R {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let mut p = MmRepository::get_profile(pool, &link.profile_id).await.map_err(err)?.ok_or("Profile not found")?;
    if matches!(p.profile.get("has_children"), Some(Value::Bool(false))) && p.profile.get("children_count") != Some(&Value::Num(0.0)) {
        super::engine::derive_after_save(&mut p.profile, "has_children");
        MmRepository::update_profile_data(pool, &p.profile).await.map_err(|error|
            super::engine::field_save_error(link.locale.pick("number of children", "تعداد فرزندان"), error))?;
        out.push(Reply::text(link.chat_id, link.locale.pick(
            "⚠️ Number of children: missing — set to zero because you answered that you have no children.",
            "⚠️ تعداد فرزند: ثبت نشده — چون «فرزند دارد: خیر» ذخیره شده، صفر ثبت شد.",
        )));
    }
    let ctx = completion_ctx(pool, &link.profile_id).await?;
    let report = p.profile.completion_report(&reg, &ctx);
    if !report.is_complete() {
        let mut wizard = Wizard::from_state(st);
        if report.issues.iter().any(|i| i.field == "photos") {
            return photo_step(pool, link, &reg, wizard, out).await;
        }
        let first = report.issues.iter().find_map(|issue| {
            let (_, _, _, key) = render::completion_guidance(issue, &reg, link.locale);
            let def = reg.get(key)?;
            (editable(def) && !def.derived && !system_field(key) && should_ask(&p.profile, key)).then(|| (key.to_owned(), issue))
        });
        if let Some((key, issue)) = first {
            if !wizard.sections.iter().flatten().any(|field| field == &key) {
                let index = section_of(&key);
                if wizard.sections.len() <= index {
                    wizard.sections.resize_with(index + 1, Vec::new);
                }
                wizard.sections[index].push(key.clone());
                wizard.sections[index].sort_by_key(|field| section_order(index, field));
            }
            return jump_to(pool, link, &reg, wizard, key, out, render::completion_issue_text(issue, &reg, link.locale)).await;
        }
        return complete(pool, link, out).await;
    }
    let mut state = st.clone();
    state["step"] = json!("confirmed");
    repo::set_state(pool, link.chat_id, &state).await.map_err(err)?;
    complete(pool, link, out).await
}

/// Whether this chat's registration has reached the collecting stage.
pub(super) async fn collecting(pool: &SqlitePool, chat_id: i64) -> Result<bool, String> {
    Ok(get(pool, chat_id).await?.map_or(false, |r| r.state == "collecting"))
}

/// The stored half of completion: activate the profile, queue the registration work, then stamp the row complete.
pub(super) async fn finish_stored(pool: &SqlitePool, link: &Link) -> Result<bool, String> {
    let chat_id = link.chat_id;
    // Re-check the full completion report here: this is the last gate before activation, so no caller (the review
    // button, the crash-repair sweep or a direct call) can activate a profile that is still incomplete.
    let registry = MmRepository::registry(pool).await.map_err(err)?;
    let Some(stored) = MmRepository::get_profile(pool, &link.profile_id).await.map_err(err)? else {
        return Ok(false);
    };
    let ctx = completion_ctx(pool, &link.profile_id).await?;
    if !stored.profile.completion_report(&registry, &ctx).is_complete() {
        return Ok(false);
    }
    MmRepository::set_status(pool, &link.profile_id, "active").await.map_err(err)?;
    // A self-registration whose phone matches an imported profile is flagged for the operator; it still activates.
    if let Err(e) = crate::intake::repo::flag_registration_duplicates(pool, &link.profile_id).await {
        log::warn!("could not flag registration duplicates for {}: {e}", link.profile_id);
    }
    crate::agent::scheduler::enqueue(pool, &link.profile_id, crate::agent::scheduler::Trigger::Registration)
        .await
        .map_err(err)?;
    let now = repo::now_str();
    let stamped = sqlx::query("UPDATE mm_registrations SET state = 'complete', completed_at = ?, updated_at = ? WHERE chat_id = ? AND state = 'collecting'")
        .bind(&now).bind(&now).bind(chat_id).execute(pool).await.map_err(err)?;
    if stamped.rows_affected() == 0 {
        return Ok(false);
    }
    crate::runtime::metrics::inc_registration("completed");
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
        let only_big5 = !report.issues.is_empty() && report.issues.iter().all(|issue| issue.field.starts_with("big5_"));
        if only_big5 {
            out.push(Reply::text(
                chat_id,
                loc.pick(
                    "Your profile is almost complete. Please answer the questionnaire with /questionnaires so your matchmaker can finish it.",
                    "پروفایل شما تقریباً کامل است. با پاسخ به پرسشنامه به مشاورتان کمک کنید آن را کامل کند. برای باز کردن پرسشنامه‌ها:\n/questionnaires",
                ),
            ));
        } else {
            let issues = render::completion_issue_list(&report, &reg, loc);
            out.push(Reply::text(
                chat_id,
                match loc {
                    Locale::En => format!("{issues}\nSend /edit to make changes."),
                    Locale::Fa => format!("{issues}\nبرای ویرایش: /edit"),
                },
            ));
        }
        return Ok(out);
    }
    if finish_stored(pool, link).await? {
        out.push(Reply::text(chat_id, render::registration_complete_text(loc)));
    }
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
    record_exit(pool, profile_id).await;
    sqlx::query("DELETE FROM mm_registrations WHERE profile_id = ?").bind(profile_id).execute(pool).await.map_err(err)?;
    repo::delete_link(pool, profile_id).await.map_err(err)?;
    MmRepository::delete_profile(pool, profile_id).await.map_err(err)?;
    MmRepository::audit_as(pool, Actor::Candidate, "registration_declined", "profile", profile_id, None).await;
    Ok(())
}

async fn archive(pool: &SqlitePool, profile_id: &str, action: &str) -> Result<(), String> {
    record_exit(pool, profile_id).await;
    let now = repo::now_str();
    sqlx::query("UPDATE mm_registrations SET state = 'abandoned', archived_at = ?, updated_at = ? WHERE profile_id = ?")
        .bind(&now).bind(&now).bind(profile_id).execute(pool).await.map_err(err)?;
    MmRepository::set_status(pool, profile_id, "deactivated").await.map_err(err)?;
    MmRepository::audit_as(pool, Actor::Candidate, action, "profile", profile_id, None).await;
    crate::runtime::metrics::inc_registration("abandoned");
    Ok(())
}

/// Record where a registration stopped, for the drop-off metric. The wizard step is used while the person is
/// collecting fields; otherwise the registration state itself is the step. Both are fixed words, never free text.
async fn record_exit(pool: &SqlitePool, profile_id: &str) {
    let row: Option<(i64, String)> = sqlx::query_as("SELECT chat_id, state FROM mm_registrations WHERE profile_id = ?")
        .bind(profile_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    let step = match row {
        Some((chat_id, state)) if state == "collecting" => repo::get_state(pool, chat_id)
            .await
            .ok()
            .flatten()
            .and_then(|state| state.get("step").and_then(|v| v.as_str()).map(str::to_string))
            .unwrap_or_else(|| "collecting".to_string()),
        Some((_, state)) => state,
        None => "unknown".to_string(),
    };
    crate::runtime::metrics::inc_registration_exit(repo::Bot::Candidate.as_str(), &step);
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
                let confirmed = repo::get_state(pool, reg.chat_id)
                    .await
                    .map_err(err)?
                    .map_or(false, |st| state_str(&st, "step").as_deref() == Some("confirmed"));
                if confirmed && p.profile.completion_report(&registry, &ctx).is_complete() {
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
