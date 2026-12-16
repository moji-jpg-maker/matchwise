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

/// `/start` in a chat that is not linked. Creates the draft profile and the link, then asks the human check.
/// A new registration always begins in Persian; `/language` still switches it.
pub async fn start(pool: &SqlitePool, chat_id: i64, user_id: i64, username: Option<&str>, _locale: Locale) -> R {
    match admit(pool, chat_id).await? {
        Admission::Blocked => return Ok(vec![]),
        Admission::DailyLimit => return Ok(vec![Reply::text(chat_id, render::registration_paused_text(Locale::Fa))]),
        Admission::HourlyLimit => return Ok(vec![Reply::text(chat_id, render::registration_busy_text(Locale::Fa))]),
        Admission::Allowed => {}
    }
    let locale = Locale::Fa;
    let profile_id = uuid::Uuid::new_v4().to_string();
    MmRepository::insert_profile_with_status(pool, &Profile::new(&profile_id), "draft").await.map_err(err)?;
    if let Err(e) = repo::create_link(pool, &profile_id, chat_id, user_id, username, locale).await {
        let _ = MmRepository::delete_profile(pool, &profile_id).await;
        return Err(format!("{e:?}"));
    }
    let challenge = nonce();
    put(pool, chat_id, user_id, username, &profile_id, "awaiting_challenge", locale, &challenge).await?;
    MmRepository::audit_as(pool, Actor::Candidate, "registration_started", "profile", &profile_id, None).await;
    crate::runtime::metrics::inc_registration("started");
    Ok(vec![challenge_prompt(chat_id, locale, &challenge)])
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
            Some(st) if state_str(&st, "flow").as_deref() == Some("register") => {
                let regs = MmRepository::registry(pool).await.map_err(err)?;
                let wizard = Wizard::from_state(&st);
                match state_str(&st, "step").as_deref() {
                    Some("review") => review(pool, link, &regs, wizard, vec![]).await,
                    Some("photo") => photo_step(pool, link, &regs, wizard, vec![]).await,
                    _ => ask_wizard(pool, link, &regs, wizard, vec![], None).await,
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
    let reg = match get(pool, chat_id).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: Some(render::registration_button_stale_text(loc)) });
            return Ok(out);
        }
        Err(e) => return Err(e),
    };
    if !ACTIVE_STATES.contains(&reg.state.as_str()) {
        let text = if reg.state == "complete" {
            render::registration_already_complete_text(loc)
        } else {
            render::registration_button_stale_text(loc)
        };
        out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: Some(text) });
        return Ok(out);
    }
    // Answering removes the keyboard from the message that was tapped.
    if let Some(mid) = message_id {
        out.push(Reply::EditMarkup { chat_id, message_id: mid, keyboard: None });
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
                crate::mm::invite::release(pool, &link.profile_id).await.map_err(err)?;
                set_state(pool, chat_id, "collecting").await?;
                let fresh = Link { consented: true, ..link.clone() };
                out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: None });
                out.extend(begin_wizard(pool, &fresh).await?);
                return Ok(());
            }
            "consent:n" => {
                discard(pool, &reg.profile_id).await?;
                out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: None });
                out.push(Reply::text(chat_id, render::consent_declined_text(loc)));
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
                out.extend(pending_date_choice(pool, link, rest).await?);
                return Ok(());
            }
            _ if rest.starts_with("prov:") => {
                out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: None });
                out.extend(pending_province_choice(pool, link, rest).await?);
                return Ok(());
            }
            "city:y" | "city:n" => {
                out.push(Reply::AnswerCallback { id: cb_id.to_string(), text: None });
                out.extend(pending_city_choice(pool, link, rest == "city:y").await?);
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
        Reply::RequestContact { chat_id, text, button_text, extra_button } => {
            Reply::RequestContact { chat_id, text: format!("{note}\n{text}"), button_text, extra_button }
        }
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
    MmRepository::update_profile_data(pool, &p.profile).await.map_err(err)?;
    let sections = build_sections(&p.profile, &reg, false);
    let queue = sections.first().cloned().unwrap_or_default();
    let wizard = Wizard { flow: "register".into(), sections, section: 0, queue, rev: nonce() };
    let welcome = Reply::text(link.chat_id, render::registration_welcome_text(link.locale));
    ask_wizard(pool, link, &reg, wizard, vec![welcome, Reply::text(link.chat_id, render::profile_template_text())], None).await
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

    let applicable = applicable_fields(&p.profile, &wizard.sections[wizard.section]);
    let skip_all = wizard.section == 5 && applicable.first().map(|k| k == &key).unwrap_or(false);
    let reply = ask_field_opts(link.chat_id, link.locale, &def, &[], true, None, skip_all, Some(&wizard.rev));
    let reply = if key == "birth_province" {
        add_button(reply, link.locale.pick("Same as where I live", "مثل محل سکونت"), "reg:likehome")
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
        let message = loc.pick("I could not read that.", "نتوانستم این را بخوانم.").to_string();
        return reprompt_invalid(pool, link, &reg, &st, &def, message).await;
    };
    save_and_advance(pool, link, &reg, &st, &key, value, Some(text.to_string())).await
}

async fn reprompt_invalid(pool: &SqlitePool, link: &Link, _reg: &FieldRegistry, st: &Json, def: &matchmaking_core::FieldDef, message: String) -> R {
    let loc = link.locale;
    let wizard = Wizard::from_state(st);
    let p = MmRepository::get_profile(pool, &link.profile_id).await.map_err(err)?.ok_or("Profile not found")?;
    let applicable = applicable_fields(&p.profile, &wizard.sections[wizard.section]);
    let skip_all = wizard.section == 5 && applicable.first().map(|k| k == &def.key).unwrap_or(false);
    Ok(vec![
        Reply::text(link.chat_id, message),
        ask_field_opts(link.chat_id, loc, def, &[], true, None, skip_all, Some(&wizard.rev)),
    ])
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
                loc.pick("Which date did you mean?", "منظورت کدام تاریخ بود؟"),
                kb,
            )])
        }
        matchmaking_core::jalaali::DateParse::Invalid => {
            reprompt_invalid(pool, link, reg, st, def, render::date_invalid_text(loc)).await
        }
    }
}

async fn pending_date_choice(pool: &SqlitePool, link: &Link, rest: &str) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    let Some(st) = repo::get_state(pool, chat_id).await.map_err(err)? else { return Ok(vec![]) };
    let Some(pending) = st.get("pending_date") else { return Ok(vec![Reply::text(chat_id, render::registration_button_stale_text(loc))]) };
    let raw = pending.get("raw").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let candidates = pending.get("candidates").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let Some(choice) = rest.strip_prefix("date:") else { return Ok(vec![]) };
    if choice == "none" {
        let reg = MmRepository::registry(pool).await.map_err(err)?;
        let def = reg.get("date_of_birth").cloned().ok_or("field missing")?;
        return reprompt_invalid(pool, link, &reg, &st, &def, render::date_invalid_text(loc)).await;
    }
    let Some(index) = choice.parse::<usize>().ok().filter(|i| *i < candidates.len()) else {
        return Ok(vec![Reply::text(chat_id, render::registration_button_stale_text(loc))]);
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
    kb.push(vec![button(loc.pick("Save it as typed", "همین را ثبت کن"), "reg:prov:raw")]);
    Ok(vec![Reply::with_keyboard(
        link.chat_id,
        loc.pick("Did you mean one of these?", "منظورتان یکی از این‌ها بود؟"),
        kb,
    )])
}

async fn pending_province_choice(pool: &SqlitePool, link: &Link, rest: &str) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    let Some(st) = repo::get_state(pool, chat_id).await.map_err(err)? else { return Ok(vec![]) };
    let Some(pending) = st.get("pending_province") else { return Ok(vec![Reply::text(chat_id, render::registration_button_stale_text(loc))]) };
    let key = pending.get("key").and_then(|v| v.as_str()).unwrap_or("province").to_string();
    let raw = pending.get("raw").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let options: Vec<String> = pending.get("options").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    let choice = rest.strip_prefix("prov:").unwrap_or("");
    let value = if choice == "raw" {
        raw.clone()
    } else {
        let Some(index) = choice.parse::<usize>().ok().filter(|i| *i < options.len()) else {
            return Ok(vec![Reply::text(chat_id, render::registration_button_stale_text(loc))]);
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
                        button(loc.pick("Yes, change it", "بله، تغییر بده"), "reg:city:y"),
                        button(loc.pick("No, keep mine", "نه، همین بماند"), "reg:city:n"),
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

async fn pending_city_choice(pool: &SqlitePool, link: &Link, accept: bool) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    let Some(st) = repo::get_state(pool, chat_id).await.map_err(err)? else { return Ok(vec![]) };
    let Some(pending) = st.get("pending_city") else { return Ok(vec![Reply::text(chat_id, render::registration_button_stale_text(loc))]) };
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
        return Ok(vec![Reply::text(link.chat_id, link.locale.pick("Your residence is not set yet.", "محل سکونت شما هنوز ثبت نشده است."))]);
    }
    p.profile.set("birth_province", Value::Text(province), Provenance::User);
    p.profile.set("birth_city", Value::Text(city), Provenance::User);
    MmRepository::update_profile_data(pool, &p.profile).await.map_err(err)?;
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
    let mut missing: std::collections::BTreeSet<&str> = report.issues.iter().map(|i| i.field.as_str()).collect();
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
            if missing.remove(key.as_str()) {
                text.push_str(&format!("• ⚠️ {}: {}\n", render::esc(def.label_for(loc)), loc.pick("not complete", "تکمیل نشده")));
                any = true;
                continue;
            }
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
    for key in missing.iter().copied().filter(|key| *key != "photos") {
        let label = reg.get(key).map_or(key, |def| def.label_for(loc));
        text.push_str(&format!("• ⚠️ {}: {}\n", render::esc(label), loc.pick("not complete", "تکمیل نشده")));
    }
    let count = ctx.photo_count;
    text.push_str(&format!("\n• {}: {}\n", loc.pick("Photos", "عکس‌ها"), super::engine::normalize_digits(&count.to_string())));
    if count == 0 {
        text.push_str(&format!("• ⚠️ {}: {}\n", loc.pick("Photos", "عکس‌ها"), loc.pick("not complete", "تکمیل نشده")));
    }
    let mut buttons: Vec<super::types::InlineButton> = vec![];
    for (index, fields) in wizard.sections.iter().enumerate() {
        if fields.is_empty() {
            continue;
        }
        buttons.push(button(
            format!("{}: {}", render::review_edit_button(loc), render::section_title(loc, index)),
            format!("edit:{}:sec:{index}", wizard.rev),
        ));
    }
    let mut kb: super::types::Keyboard = buttons.chunks(2).map(|c| c.to_vec()).collect();
    kb.push(vec![button(render::review_confirm_button(loc), format!("edit:{}:finish", wizard.rev))]);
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
async fn jump_to(pool: &SqlitePool, link: &Link, reg: &FieldRegistry, mut wizard: Wizard, key: String, out: Vec<Reply>) -> R {
    if let Some(index) = wizard.sections.iter().position(|s| s.contains(&key)) {
        wizard.section = index;
        let position = wizard.sections[index].iter().position(|k| *k == key).unwrap_or(0);
        wizard.queue = wizard.sections[index][position..].to_vec();
    }
    let note = Some(match link.locale {
        Locale::En => "⚠️ Some details are still missing.".to_string(),
        Locale::Fa => "⚠️ برخی اطلاعات هنوز ناقص است.".to_string(),
    });
    ask_wizard(pool, link, reg, wizard, out, note).await
}

/// Confirm the review screen and finish. An incomplete profile jumps to the first missing question and keeps the
/// state; a complete one is stamped `confirmed` first so a crash is repaired by the sweep.
pub async fn confirm(pool: &SqlitePool, link: &Link, st: &Json, out: Vec<Reply>) -> R {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let p = MmRepository::get_profile(pool, &link.profile_id).await.map_err(err)?.ok_or("Profile not found")?;
    let ctx = completion_ctx(pool, &link.profile_id).await?;
    let report = p.profile.completion_report(&reg, &ctx);
    if !report.is_complete() {
        let mut wizard = Wizard::from_state(st);
        if report.issues.iter().any(|i| i.field == "photos") {
            return photo_step(pool, link, &reg, wizard, out).await;
        }
        let first = report.issues.iter().find_map(|issue| {
            let key = match issue.field.as_str() {
                "partner_age_max" => "partner_age_min",
                "partner_height_max" => "partner_height_min",
                "children_count" if matches!(p.profile.get("has_children"), Some(Value::Bool(true))) => "children",
                "children_count" => "has_children",
                key => key,
            };
            let def = reg.get(key)?;
            (editable(def) && !def.derived && !system_field(key) && should_ask(&p.profile, key)).then(|| key.to_owned())
        });
        if let Some(key) = first {
            if !wizard.sections.iter().flatten().any(|field| field == &key) {
                let index = section_of(&key);
                if wizard.sections.len() <= index {
                    wizard.sections.resize_with(index + 1, Vec::new);
                }
                wizard.sections[index].push(key.clone());
                wizard.sections[index].sort_by_key(|field| section_order(index, field));
            }
            return jump_to(pool, link, &reg, wizard, key, out).await;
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
    if let Err(e) = crate::intake::repo::flag_phone_duplicate(pool, &link.profile_id).await {
        log::warn!("could not flag a duplicate phone for {}: {e}", link.profile_id);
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
