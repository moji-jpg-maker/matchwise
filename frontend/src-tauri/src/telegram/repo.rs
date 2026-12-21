//! Persistence for the Telegram adapter.

use super::types::Keyboard;
use crate::mm::repository::ORG;
use chrono::{Duration, Utc};
use matchmaking_core::Locale;
use rand::RngCore;
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};
use std::collections::BTreeMap;

fn bad(msg: impl Into<String>) -> sqlx::Error {
    sqlx::Error::Protocol(msg.into())
}

/// Which bot a ledger or outbox row belongs to. The same Telegram `update_id` can arrive from both bots, and
/// each bot only ever sends its own outbox rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Bot {
    #[default]
    Candidate,
    Staff,
}

impl Bot {
    pub fn as_str(self) -> &'static str {
        match self {
            Bot::Candidate => "candidate",
            Bot::Staff => "staff",
        }
    }
}

pub fn now_str() -> String {
    Utc::now().to_rfc3339()
}

/// Text of the consent notice is versioned: bump this when it changes so people are asked again.
///
/// Version 2 adds photos: a photo sent to the bot is now kept with the profile, and nobody agreed to that under
/// version 1. Version 3 adds self-registration and says plainly that a model provider may process redacted profile
/// data and that other candidates only ever see an approved introduction card. A link on an older version is asked
/// again, and nothing is stored from it until it agrees.
pub const CONSENT_VERSION: i64 = 4;
pub const INVITE_HOURS: i64 = 48;
pub const MAX_FAILED_CODES: i64 = 5;
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTVWXYZ23456789"; // no 0/O, 1/I/L, U
const CODE_LEN: usize = 10;

// ------------------------------------------------------------------ settings (mm_meta)

pub async fn get_meta(pool: &SqlitePool, key: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT value FROM mm_meta WHERE org_id = ? AND key = ?").bind(ORG).bind(key).fetch_optional(pool).await
}

pub async fn set_meta(pool: &SqlitePool, key: &str, value: &str) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO mm_meta (org_id, key, value) VALUES (?, ?, ?) ON CONFLICT(org_id, key) DO UPDATE SET value = excluded.value")
        .bind(ORG).bind(key).bind(value).execute(pool).await?;
    Ok(())
}

pub async fn delete_meta(pool: &SqlitePool, key: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM mm_meta WHERE org_id = ? AND key = ?").bind(ORG).bind(key).execute(pool).await?;
    Ok(())
}

pub async fn introduction_fields(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    match get_meta(pool, "telegram_intro_fields").await? {
        Some(j) => serde_json::from_str(&j).map_err(|e| bad(e.to_string())),
        None => Ok(matchmaking_core::DEFAULT_INTRODUCTION_FIELDS.iter().map(|s| s.to_string()).collect()),
    }
}

pub async fn show_first_name(pool: &SqlitePool) -> Result<bool, sqlx::Error> {
    Ok(get_meta(pool, "telegram_show_first_name").await?.map_or(true, |v| v == "1"))
}

pub async fn set_sharing(pool: &SqlitePool, fields: &[String], show_first_name: bool) -> Result<(), sqlx::Error> {
    set_meta(pool, "telegram_intro_fields", &serde_json::to_string(fields).map_err(|e| bad(e.to_string()))?).await?;
    set_meta(pool, "telegram_show_first_name", if show_first_name { "1" } else { "0" }).await
}

/// The meta key the last handled update id is stored under, per bot.
fn last_update_key(bot: Bot) -> &'static str {
    match bot {
        Bot::Candidate => "telegram_last_update_id",
        Bot::Staff => "staff_last_update_id",
    }
}

pub async fn last_update_id(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    last_update_id_bot(pool, Bot::Candidate).await
}

pub async fn last_update_id_bot(pool: &SqlitePool, bot: Bot) -> Result<i64, sqlx::Error> {
    Ok(get_meta(pool, last_update_key(bot)).await?.and_then(|v| v.parse().ok()).unwrap_or(0))
}

pub async fn set_last_update_id(pool: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    set_last_update_id_bot(pool, Bot::Candidate, id).await
}

pub async fn set_last_update_id_bot(pool: &SqlitePool, bot: Bot, id: i64) -> Result<(), sqlx::Error> {
    set_meta(pool, last_update_key(bot), &id.to_string()).await
}

// ------------------------------------------------------------------ update ledger

/// A claimed update is replayed at most this many times before it is set aside, so one update that crashes its
/// handler cannot keep the bot in a restart loop.
pub const MAX_UPDATE_ATTEMPTS: i64 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    Fresh,
    /// A previous run claimed it and never finished.
    Retry,
    Done,
}

pub async fn claim_update(pool: &SqlitePool, update_id: i64) -> Result<Claim, sqlx::Error> {
    claim_update_bot(pool, Bot::Candidate, update_id).await
}

pub async fn claim_update_bot(pool: &SqlitePool, bot: Bot, update_id: i64) -> Result<Claim, sqlx::Error> {
    let inserted = sqlx::query("INSERT OR IGNORE INTO mm_telegram_updates (bot, update_id, state, attempts, at) VALUES (?, ?, 'claimed', 1, ?)")
        .bind(bot.as_str()).bind(update_id).bind(now_str()).execute(pool).await?.rows_affected();
    if inserted == 1 {
        return Ok(Claim::Fresh);
    }
    let (state, attempts): (String, i64) = sqlx::query_as("SELECT state, attempts FROM mm_telegram_updates WHERE bot = ? AND update_id = ?").bind(bot.as_str()).bind(update_id).fetch_one(pool).await?;
    if state != "claimed" {
        return Ok(Claim::Done);
    }
    if attempts >= MAX_UPDATE_ATTEMPTS {
        sqlx::query("UPDATE mm_telegram_updates SET state = 'poison' WHERE bot = ? AND update_id = ?").bind(bot.as_str()).bind(update_id).execute(pool).await?;
        return Ok(Claim::Done);
    }
    sqlx::query("UPDATE mm_telegram_updates SET attempts = attempts + 1 WHERE bot = ? AND update_id = ?").bind(bot.as_str()).bind(update_id).execute(pool).await?;
    Ok(Claim::Retry)
}

pub async fn finish_update(pool: &SqlitePool, update_id: i64) -> Result<(), sqlx::Error> {
    finish_update_bot(pool, Bot::Candidate, update_id).await
}

pub async fn finish_update_bot(pool: &SqlitePool, bot: Bot, update_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE mm_telegram_updates SET state = 'done' WHERE bot = ? AND update_id = ? AND state = 'claimed'").bind(bot.as_str()).bind(update_id).execute(pool).await?;
    Ok(())
}

pub async fn purge_updates(pool: &SqlitePool, days: i64) -> Result<u64, sqlx::Error> {
    let cutoff = (Utc::now() - Duration::days(days)).to_rfc3339();
    Ok(sqlx::query("DELETE FROM mm_telegram_updates WHERE at < ?").bind(cutoff).execute(pool).await?.rows_affected())
}

/// The person blocked the bot: stop messaging them. Their profile and link stay.
pub async fn set_notifications_by_chat(pool: &SqlitePool, chat_id: i64, enabled: bool) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query("UPDATE mm_telegram_links SET notifications_enabled = ? WHERE chat_id = ?").bind(enabled).bind(chat_id).execute(pool).await?.rows_affected())
}

// ------------------------------------------------------------------ links

#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    pub profile_id: String,
    pub chat_id: i64,
    pub username: Option<String>,
    pub linked_at: String,
    /// Agreed to the current version of the notice.
    pub consented: bool,
    pub notifications_enabled: bool,
    pub locale: Locale,
}

fn row_to_link(r: &sqlx::sqlite::SqliteRow) -> Link {
    let version: Option<i64> = r.get("consent_version");
    let at: Option<String> = r.get("consented_at");
    Link {
        profile_id: r.get("profile_id"),
        chat_id: r.get("chat_id"),
        username: r.get("username"),
        linked_at: r.get("linked_at"),
        consented: at.is_some() && version == Some(CONSENT_VERSION),
        notifications_enabled: r.get::<i64, _>("notifications_enabled") != 0,
        locale: Locale::parse_or_default(&r.get::<String, _>("language")),
    }
}

const LINK_COLS: &str = "profile_id, chat_id, username, linked_at, consent_version, consented_at, notifications_enabled, language";

pub async fn link_by_chat(pool: &SqlitePool, chat_id: i64) -> Result<Option<Link>, sqlx::Error> {
    let r = sqlx::query(&format!("SELECT {LINK_COLS} FROM mm_telegram_links WHERE chat_id = ?")).bind(chat_id).fetch_optional(pool).await?;
    Ok(r.as_ref().map(row_to_link))
}

pub async fn link_by_profile(pool: &SqlitePool, profile_id: &str) -> Result<Option<Link>, sqlx::Error> {
    let r = sqlx::query(&format!("SELECT {LINK_COLS} FROM mm_telegram_links WHERE profile_id = ?")).bind(profile_id).fetch_optional(pool).await?;
    Ok(r.as_ref().map(row_to_link))
}

#[derive(Debug, PartialEq, Eq)]
pub enum LinkError {
    ProfileHasChat,
    ChatHasProfile,
    Db(String),
}

pub async fn create_link(pool: &SqlitePool, profile_id: &str, chat_id: i64, user_id: i64, username: Option<&str>, locale: Locale) -> Result<(), LinkError> {
    let db = |e: sqlx::Error| LinkError::Db(e.to_string());
    if link_by_profile(pool, profile_id).await.map_err(db)?.is_some() {
        return Err(LinkError::ProfileHasChat);
    }
    if link_by_chat(pool, chat_id).await.map_err(db)?.is_some() {
        return Err(LinkError::ChatHasProfile);
    }
    sqlx::query("INSERT INTO mm_telegram_links (profile_id, chat_id, telegram_user_id, username, linked_at, language) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(profile_id).bind(chat_id).bind(user_id).bind(username).bind(now_str()).bind(locale.code())
        .execute(pool).await.map_err(db)?;
    Ok(())
}

pub async fn set_consent(pool: &SqlitePool, profile_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE mm_telegram_links SET consent_version = ?, consented_at = ? WHERE profile_id = ?")
        .bind(CONSENT_VERSION).bind(now_str()).bind(profile_id).execute(pool).await?;
    Ok(())
}

pub async fn set_language(pool: &SqlitePool, profile_id: &str, locale: Locale) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE mm_telegram_links SET language = ? WHERE profile_id = ?").bind(locale.code()).bind(profile_id).execute(pool).await?;
    Ok(())
}

pub async fn set_notifications(pool: &SqlitePool, profile_id: &str, enabled: bool) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE mm_telegram_links SET notifications_enabled = ? WHERE profile_id = ?").bind(enabled).bind(profile_id).execute(pool).await?;
    Ok(())
}

/// Remove the link, pending messages and conversation state. The profile itself is untouched.
pub async fn delete_link(pool: &SqlitePool, profile_id: &str) -> Result<(), sqlx::Error> {
    let chat: Option<i64> = sqlx::query_scalar("SELECT chat_id FROM mm_telegram_links WHERE profile_id = ?").bind(profile_id).fetch_optional(pool).await?;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("UPDATE mm_outbox SET status = 'cancelled' WHERE profile_id = ? AND status = 'pending'").bind(profile_id).execute(&mut *tx).await?;
    if let Some(c) = chat {
        sqlx::query("DELETE FROM mm_telegram_state WHERE chat_id = ?").bind(c).execute(&mut *tx).await?;
    }
    sqlx::query("DELETE FROM mm_telegram_links WHERE profile_id = ?").bind(profile_id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

// ------------------------------------------------------------------ invites

fn hash_code(code: &str) -> String {
    let mut h = Sha256::new();
    h.update(code.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Upper-case, drop separators and anything that is not a letter or digit.
pub fn normalize_code(raw: &str) -> String {
    raw.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_uppercase()
}

pub struct Invite {
    /// Shown once; only its hash is stored.
    pub code: String,
    pub expires_at: String,
}

/// Create an invite for a profile, revoking any unused earlier one.
pub async fn create_invite(pool: &SqlitePool, profile_id: &str) -> Result<Invite, sqlx::Error> {
    let mut rng = rand::rngs::OsRng;
    let mut code = String::with_capacity(CODE_LEN);
    for _ in 0..CODE_LEN {
        // rejection sampling keeps the distribution uniform
        loop {
            let mut b = [0u8; 1];
            rng.fill_bytes(&mut b);
            if (b[0] as usize) < 240 {
                code.push(CODE_ALPHABET[(b[0] as usize) % CODE_ALPHABET.len()] as char);
                break;
            }
        }
    }
    let now = Utc::now();
    let expires = (now + Duration::hours(INVITE_HOURS)).to_rfc3339();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("UPDATE mm_telegram_invites SET revoked = 1 WHERE profile_id = ? AND used_at IS NULL").bind(profile_id).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO mm_telegram_invites (profile_id, code_hash, created_at, expires_at) VALUES (?, ?, ?, ?)")
        .bind(profile_id).bind(hash_code(&code)).bind(now.to_rfc3339()).bind(&expires)
        .execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Invite { code, expires_at: expires })
}

#[derive(Debug, PartialEq, Eq)]
pub enum InviteError {
    Invalid,
    Used,
    Expired,
}

/// Single use: the code is marked used in the same statement that checks it.
pub async fn redeem_invite(pool: &SqlitePool, raw_code: &str) -> Result<Result<String, InviteError>, sqlx::Error> {
    let code = normalize_code(raw_code);
    if code.len() != CODE_LEN {
        return Ok(Err(InviteError::Invalid));
    }
    let row = sqlx::query("SELECT id, profile_id, expires_at, used_at, revoked FROM mm_telegram_invites WHERE code_hash = ?")
        .bind(hash_code(&code)).fetch_optional(pool).await?;
    let Some(row) = row else { return Ok(Err(InviteError::Invalid)) };
    if row.get::<i64, _>("revoked") != 0 {
        return Ok(Err(InviteError::Invalid));
    }
    if row.get::<Option<String>, _>("used_at").is_some() {
        return Ok(Err(InviteError::Used));
    }
    let expires: String = row.get("expires_at");
    let expired = chrono::DateTime::parse_from_rfc3339(&expires).map(|e| e < Utc::now()).unwrap_or(true);
    if expired {
        return Ok(Err(InviteError::Expired));
    }
    let id: i64 = row.get("id");
    let n = sqlx::query("UPDATE mm_telegram_invites SET used_at = ? WHERE id = ? AND used_at IS NULL AND revoked = 0")
        .bind(now_str()).bind(id).execute(pool).await?.rows_affected();
    if n != 1 {
        return Ok(Err(InviteError::Used));
    }
    Ok(Ok(row.get("profile_id")))
}

pub async fn has_open_invite(pool: &SqlitePool, profile_id: &str) -> Result<bool, sqlx::Error> {
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_telegram_invites WHERE profile_id = ? AND used_at IS NULL AND revoked = 0 AND expires_at > ?")
        .bind(profile_id).bind(now_str()).fetch_one(pool).await?;
    Ok(n > 0)
}

pub async fn record_failed_attempt(pool: &SqlitePool, chat_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO mm_telegram_attempts (chat_id, at) VALUES (?, ?)").bind(chat_id).bind(now_str()).execute(pool).await?;
    Ok(())
}

pub async fn failed_attempts_last_hour(pool: &SqlitePool, chat_id: i64) -> Result<i64, sqlx::Error> {
    let since = (Utc::now() - Duration::hours(1)).to_rfc3339();
    sqlx::query("DELETE FROM mm_telegram_attempts WHERE at < ?").bind(&since).execute(pool).await?;
    sqlx::query_scalar("SELECT count(*) FROM mm_telegram_attempts WHERE chat_id = ? AND at >= ?").bind(chat_id).bind(since).fetch_one(pool).await
}

// ------------------------------------------------------------------ conversation state

pub async fn get_state(pool: &SqlitePool, chat_id: i64) -> Result<Option<serde_json::Value>, sqlx::Error> {
    let s: Option<String> = sqlx::query_scalar("SELECT state FROM mm_telegram_state WHERE chat_id = ?").bind(chat_id).fetch_optional(pool).await?;
    s.map(|s| serde_json::from_str(&s).map_err(|e| bad(e.to_string()))).transpose()
}

pub async fn set_state(pool: &SqlitePool, chat_id: i64, state: &serde_json::Value) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO mm_telegram_state (chat_id, state, updated_at) VALUES (?, ?, ?) ON CONFLICT(chat_id) DO UPDATE SET state = excluded.state, updated_at = excluded.updated_at")
        .bind(chat_id).bind(state.to_string()).bind(now_str()).execute(pool).await?;
    Ok(())
}

pub async fn clear_state(pool: &SqlitePool, chat_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM mm_telegram_state WHERE chat_id = ?").bind(chat_id).execute(pool).await?;
    Ok(())
}

// ------------------------------------------------------------------ albums

/// What an album has already spent: its one reply and its one line in the inbox.
#[derive(Default)]
struct AlbumUse {
    replied: bool,
    noted: bool,
    template_read: bool,
    /// The acknowledgment message the album's first kept photo was answered with, so later photos join it.
    ack_message_id: Option<i64>,
}

/// Albums heard from so far, keyed by `(chat_id, media_group_id)`.
static ALBUMS: std::sync::Mutex<Vec<(i64, String, AlbumUse)>> = std::sync::Mutex::new(Vec::new());
const MAX_ALBUMS: usize = 500;

/// Spend one of an album's allowances and report whether it was still free.
fn spend_album(chat_id: i64, media_group_id: Option<&str>, pick: impl Fn(&mut AlbumUse) -> &mut bool) -> bool {
    let Some(group) = media_group_id else {
        // Not an album: every photo is its own thing, so it spends nothing.
        return true;
    };
    let Ok(mut albums) = ALBUMS.lock() else { return true };
    let slot = match albums.iter().position(|(c, g, _)| *c == chat_id && g == group) {
        Some(i) => i,
        None => {
            if albums.len() >= MAX_ALBUMS {
                albums.remove(0);
            }
            albums.push((chat_id, group.to_string(), AlbumUse::default()));
            albums.len() - 1
        }
    };
    let spent = pick(&mut albums[slot].2);
    if *spent {
        return false;
    }
    *spent = true;
    true
}

/// Whether this is the photo that answers for its album. An album reaches the bot as one update per photo, so
/// without this the person would get a reply per photo. The claim is recorded in the same call, so two photos of
/// one album cannot both see `true`.
///
/// The record is kept in memory on purpose: losing it on a restart can only mean a second reply, never a lost
/// photo, and it is capped so a long-running bot cannot grow without bound.
pub fn first_of_album(chat_id: i64, media_group_id: Option<&str>) -> bool {
    spend_album(chat_id, media_group_id, |use_| &mut use_.replied)
}

/// The same, for the album's single line in the inbox. Kept apart from the reply so a photo that is refused does
/// not use up the line the rest of the album should still leave.
pub fn first_kept_of_album(chat_id: i64, media_group_id: Option<&str>) -> bool {
    spend_album(chat_id, media_group_id, |use_| &mut use_.noted)
}

pub(super) fn first_template_of_album(chat_id: i64, media_group_id: Option<&str>) -> bool {
    spend_album(chat_id, media_group_id, |album| &mut album.template_read)
}

/// Remember the acknowledgment message an album was answered with. Later photos of the same album read it back and
/// record it on their own rows, so one edit can report the whole album's outcome.
pub fn remember_album_ack(chat_id: i64, media_group_id: &str, message_id: i64) {
    let Ok(mut albums) = ALBUMS.lock() else { return };
    if let Some((_, _, use_)) = albums.iter_mut().find(|(c, g, _)| *c == chat_id && g == media_group_id) {
        use_.ack_message_id = Some(message_id);
    }
}

/// The acknowledgment message an album is using, if its first photo has been answered yet.
pub fn album_ack(chat_id: i64, media_group_id: &str) -> Option<i64> {
    let albums = ALBUMS.lock().ok()?;
    albums
        .iter()
        .find(|(c, g, _)| *c == chat_id && g == media_group_id)
        .and_then(|(_, _, use_)| use_.ack_message_id)
}

// ------------------------------------------------------------------ outbox

#[derive(Debug, Clone)]
pub struct OutboxRow {
    pub id: i64,
    pub bot: Bot,
    pub actor: String,
    pub profile_id: Option<String>,
    /// Set only for staff rows: the chat the message goes to.
    pub chat_id: Option<i64>,
    pub kind: String,
    pub text: String,
    pub keyboard: Option<Keyboard>,
    pub media: Vec<String>,
    pub media_sent_at: Option<String>,
    pub match_id: Option<String>,
    pub attempts: i64,
    pub status: String,
    pub created_at: String,
    pub sent_at: Option<String>,
    pub last_error: Option<String>,
}

fn row_to_outbox(r: &sqlx::sqlite::SqliteRow) -> Result<OutboxRow, sqlx::Error> {
    let kb: Option<String> = r.get("keyboard");
    let media: Vec<String> = r
        .get::<Option<String>, _>("media")
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    let bot = match r.get::<String, _>("bot").as_str() {
        "staff" => Bot::Staff,
        _ => Bot::Candidate,
    };
    Ok(OutboxRow {
        id: r.get("id"),
        bot,
        actor: r.get("actor"),
        profile_id: r.get("profile_id"),
        chat_id: r.get("chat_id"),
        kind: r.get("kind"),
        text: r.get("text"),
        keyboard: kb.map(|k| serde_json::from_str(&k).map_err(|e| bad(e.to_string()))).transpose()?,
        media,
        media_sent_at: r.get("media_sent_at"),
        match_id: r.get("match_id"),
        attempts: r.get("attempts"),
        status: r.get("status"),
        created_at: r.get("created_at"),
        sent_at: r.get("sent_at"),
        last_error: r.get("last_error"),
    })
}

const OUTBOX_COLS: &str = "id, bot, actor, profile_id, chat_id, kind, text, keyboard, media, media_sent_at, match_id, attempts, status, created_at, sent_at, last_error";

pub async fn enqueue(pool: &SqlitePool, profile_id: &str, kind: &str, text: &str, keyboard: Option<&Keyboard>, match_id: Option<&str>) -> Result<i64, sqlx::Error> {
    let mut connection = pool.acquire().await?;
    enqueue_on_as(&mut connection, matchmaking_core::autonomy::Actor::System, profile_id, kind, text, keyboard, match_id).await
}

/// Queue a message that first sends the profile's photos (by id) and then the text.
pub async fn enqueue_with_media(pool: &SqlitePool, profile_id: &str, kind: &str, text: &str, keyboard: Option<&Keyboard>, match_id: Option<&str>, media: &[String]) -> Result<i64, sqlx::Error> {
    let mut connection = pool.acquire().await?;
    enqueue_on_as_with_media(&mut connection, matchmaking_core::autonomy::Actor::System, profile_id, kind, text, keyboard, match_id, media).await
}

/// Queue a message the staff bot will send to a staff chat. A staff row has a chat and no profile.
pub async fn enqueue_staff(pool: &SqlitePool, chat_id: i64, kind: &str, text: &str, keyboard: Option<&Keyboard>) -> Result<i64, sqlx::Error> {
    let now = now_str();
    let kb = keyboard.map(|k| serde_json::to_string(k)).transpose().map_err(|e| bad(e.to_string()))?;
    let r = sqlx::query("INSERT INTO mm_outbox (bot, chat_id, kind, text, keyboard, status, attempts, next_attempt_at, created_at, actor) VALUES ('staff', ?, ?, ?, ?, 'pending', 0, ?, ?, 'system')")
        .bind(chat_id).bind(kind).bind(text).bind(kb).bind(&now).bind(&now)
        .execute(pool).await?;
    Ok(r.last_insert_rowid())
}

/// Queue a staff message that must not be retried before `delay_secs` have passed. Used when a reply was
/// rate-limited: it goes to the outbox with the delay Telegram asked for instead of being lost.
pub async fn enqueue_staff_delayed(pool: &SqlitePool, chat_id: i64, kind: &str, text: &str, keyboard: Option<&Keyboard>, delay_secs: u64) -> Result<i64, sqlx::Error> {
    let now = now_str();
    let next = (Utc::now() + Duration::seconds(delay_secs as i64 + 1)).to_rfc3339();
    let kb = keyboard.map(|k| serde_json::to_string(k)).transpose().map_err(|e| bad(e.to_string()))?;
    let r = sqlx::query("INSERT INTO mm_outbox (bot, chat_id, kind, text, keyboard, status, attempts, next_attempt_at, created_at, actor) VALUES ('staff', ?, ?, ?, ?, 'pending', 0, ?, ?, 'system')")
        .bind(chat_id).bind(kind).bind(text).bind(kb).bind(&next).bind(&now)
        .execute(pool).await?;
    Ok(r.last_insert_rowid())
}

pub(crate) async fn enqueue_on_as(connection: &mut sqlx::SqliteConnection, actor: matchmaking_core::autonomy::Actor, profile_id: &str, kind: &str, text: &str, keyboard: Option<&Keyboard>, match_id: Option<&str>) -> Result<i64, sqlx::Error> {
    enqueue_on_as_with_media(connection, actor, profile_id, kind, text, keyboard, match_id, &[]).await
}

pub(crate) async fn enqueue_on_as_with_media(
    connection: &mut sqlx::SqliteConnection,
    actor: matchmaking_core::autonomy::Actor,
    profile_id: &str,
    kind: &str,
    text: &str,
    keyboard: Option<&Keyboard>,
    match_id: Option<&str>,
    media: &[String],
) -> Result<i64, sqlx::Error> {
    let now = now_str();
    let kb = keyboard.map(|k| serde_json::to_string(k)).transpose().map_err(|e| bad(e.to_string()))?;
    let media = if media.is_empty() { None } else { Some(serde_json::to_string(media).map_err(|e| bad(e.to_string()))?) };
    let r = sqlx::query("INSERT INTO mm_outbox (bot, profile_id, kind, text, keyboard, media, match_id, status, attempts, next_attempt_at, created_at, actor) VALUES ('candidate', ?, ?, ?, ?, ?, ?, 'pending', 0, ?, ?, ?)")
        .bind(profile_id).bind(kind).bind(text).bind(kb).bind(media).bind(match_id).bind(&now).bind(&now).bind(actor.as_text())
        .execute(connection).await?;
    Ok(r.last_insert_rowid())
}

/// Record that the queued photos have gone out, so a retry only sends the text.
pub async fn mark_media_sent(pool: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE mm_outbox SET media_sent_at = ? WHERE id = ?").bind(now_str()).bind(id).execute(pool).await?;
    Ok(())
}

/// The profile's photos that can be shared, in display order. Failed photos are never introduced.
pub async fn shareable_photo_ids(pool: &SqlitePool, profile_id: &str) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM mm_profile_photos WHERE profile_id = ? AND status != 'failed' ORDER BY position, created_at")
        .bind(profile_id)
        .fetch_all(pool)
        .await
}

pub async fn due(pool: &SqlitePool, limit: i64) -> Result<Vec<OutboxRow>, sqlx::Error> {
    due_bot(pool, Bot::Candidate, limit).await
}

pub async fn due_bot(pool: &SqlitePool, bot: Bot, limit: i64) -> Result<Vec<OutboxRow>, sqlx::Error> {
    let rows = sqlx::query(&format!("SELECT {OUTBOX_COLS} FROM mm_outbox WHERE bot = ? AND status = 'pending' AND next_attempt_at <= ? ORDER BY id LIMIT ?"))
        .bind(bot.as_str()).bind(now_str()).bind(limit).fetch_all(pool).await?;
    rows.iter().map(row_to_outbox).collect()
}

pub(super) async fn enqueue_reply_retry(pool: &SqlitePool, bot: Bot, update_id: i64, reply_index: usize, chat_id: i64, text: &str, keyboard: Option<&Keyboard>) -> Result<(), sqlx::Error> {
    enqueue_notice_retry(pool, bot, format!("reply:{}:{update_id}:{reply_index}", bot.as_str()), chat_id, text, keyboard).await
}

pub(super) async fn enqueue_notice_retry(pool: &SqlitePool, bot: Bot, dedupe_key: String, chat_id: i64, text: &str, keyboard: Option<&Keyboard>) -> Result<(), sqlx::Error> {
    let profile_id = match bot {
        Bot::Candidate => match link_by_chat(pool, chat_id).await?.filter(|link| link.consented) {
            Some(link) => Some(link.profile_id),
            None => return Ok(()),
        },
        Bot::Staff => None,
    };
    let keyboard = keyboard.map(serde_json::to_string).transpose().map_err(|error| bad(error.to_string()))?;
    let now = now_str();
    let due = (Utc::now() + Duration::seconds(60)).to_rfc3339();
    sqlx::query("INSERT INTO mm_outbox (bot, profile_id, chat_id, kind, text, keyboard, next_attempt_at, created_at, dedupe_key)
        VALUES (?, ?, ?, 'direct_reply', ?, ?, ?, ?, ?) ON CONFLICT(dedupe_key) DO NOTHING")
        .bind(bot.as_str()).bind(profile_id).bind(chat_id).bind(text).bind(keyboard).bind(due).bind(now)
        .bind(dedupe_key).execute(pool).await?;
    Ok(())
}

pub(crate) fn delivery_error_category(error: Option<&str>) -> &'static str {
    match error.unwrap_or_default() {
        error if error.contains("blocked the bot") => "recipient unavailable",
        error if error.starts_with("network problem") => "network",
        error if error.starts_with("rate limited") => "rate limit",
        error if error.starts_with("Telegram rejected the request") => "request rejected",
        _ => "delivery error",
    }
}

pub(super) async fn record_relay_failure(pool: &SqlitePool, sender: &Link, match_id: &str, key: Option<(i64, usize)>) -> Result<(), sqlx::Error> {
    let unique = key.map_or_else(|| uuid::Uuid::new_v4().to_string(), |(update, index)| format!("{update}:{index}"));
    let now = now_str();
    sqlx::query("INSERT INTO mm_activity (audience, profile_id, parameters, kind, dedupe_key, delivery_state, created_at, updated_at)
        VALUES ('staff', ?, ?, 'delivery_failed', ?, 'failed', ?, ?) ON CONFLICT(dedupe_key) DO NOTHING")
        .bind(&sender.profile_id).bind(serde_json::json!({"match_id": match_id}).to_string()).bind(format!("relay:{unique}")).bind(&now).bind(&now).execute(pool).await?;
    Ok(())
}

pub(crate) async fn delivery_failures(pool: &SqlitePool) -> Result<Vec<(String, Option<String>, String, Option<String>)>, sqlx::Error> {
    sqlx::query_as("SELECT COALESCE(o.kind, CASE WHEN a.dedupe_key LIKE 'relay:%' THEN 'chat_relay' ELSE 'identity_notice' END), a.profile_id, a.created_at, o.last_error
        FROM mm_activity a LEFT JOIN mm_outbox o ON a.dedupe_key = 'outbox:' || o.id || ':staff:failed'
        WHERE a.audience = 'staff' AND a.kind = 'delivery_failed' ORDER BY a.id DESC LIMIT 20")
        .fetch_all(pool).await
}

pub async fn mark_sent(pool: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE mm_outbox SET status = 'sent', sent_at = ?, attempts = attempts + 1, last_error = NULL WHERE id = ?").bind(now_str()).bind(id).execute(pool).await?;
    Ok(())
}

/// Record a failed attempt. With `retry_in_secs` the message stays pending and is retried later; without, it is given up.
pub async fn mark_failed(pool: &SqlitePool, id: i64, error: &str, retry_in_secs: Option<i64>) -> Result<(), sqlx::Error> {
    match retry_in_secs {
        Some(s) => {
            let next = (Utc::now() + Duration::seconds(s)).to_rfc3339();
            sqlx::query("UPDATE mm_outbox SET attempts = attempts + 1, last_error = ?, next_attempt_at = ? WHERE id = ?").bind(error).bind(next).bind(id).execute(pool).await?;
        }
        None => {
            let mut tx = pool.begin().await?;
            let changed = sqlx::query("UPDATE mm_outbox SET status = 'failed', attempts = attempts + 1, last_error = ? WHERE id = ? AND status = 'pending'")
                .bind(error).bind(id).execute(&mut *tx).await?;
            if changed.rows_affected() > 0 {
                let now = now_str();
                for audience in ["candidate", "staff"] {
                    sqlx::query("INSERT INTO mm_activity (audience, profile_id, kind, dedupe_key, delivery_state, created_at, updated_at)
                        SELECT ?, profile_id, 'delivery_failed', ?, 'failed', ?, ? FROM mm_outbox
                        WHERE id = ? AND (? = 'staff' OR profile_id IS NOT NULL) ON CONFLICT(dedupe_key) DO NOTHING")
                        .bind(audience).bind(format!("outbox:{id}:{audience}:failed")).bind(&now).bind(&now)
                        .bind(id).bind(audience).execute(&mut *tx).await?;
                }
            }
            tx.commit().await?;
        }
    }
    Ok(())
}

pub async fn cancel(pool: &SqlitePool, id: i64, why: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE mm_outbox SET status = 'cancelled', last_error = ? WHERE id = ?").bind(why).bind(id).execute(pool).await?;
    Ok(())
}

pub async fn outbox_for_profile(pool: &SqlitePool, profile_id: &str, limit: i64) -> Result<Vec<OutboxRow>, sqlx::Error> {
    let rows = sqlx::query(&format!("SELECT {OUTBOX_COLS} FROM mm_outbox WHERE profile_id = ? ORDER BY id DESC LIMIT ?")).bind(profile_id).bind(limit).fetch_all(pool).await?;
    rows.iter().map(row_to_outbox).collect()
}

pub async fn count_kind(pool: &SqlitePool, profile_id: &str, kind: &str, match_id: Option<&str>) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM mm_outbox WHERE profile_id = ? AND kind = ? AND status != 'cancelled' AND (? IS NULL OR match_id = ?)")
        .bind(profile_id).bind(kind).bind(match_id).bind(match_id).fetch_one(pool).await
}

pub async fn last_created(pool: &SqlitePool, profile_id: &str, kinds: &[&str], match_id: Option<&str>) -> Result<Option<String>, sqlx::Error> {
    let list = kinds.iter().map(|k| format!("'{}'", k.replace('\'', ""))).collect::<Vec<_>>().join(",");
    sqlx::query_scalar(&format!("SELECT max(created_at) FROM mm_outbox WHERE profile_id = ? AND kind IN ({list}) AND status != 'cancelled' AND (? IS NULL OR match_id = ?)"))
        .bind(profile_id).bind(match_id).bind(match_id).fetch_one(pool).await
}

/// Delete delivered or abandoned messages older than `days` (the conversation log is kept separately).
pub async fn purge_outbox(pool: &SqlitePool, days: i64) -> Result<u64, sqlx::Error> {
    let cutoff = (Utc::now() - Duration::days(days)).to_rfc3339();
    Ok(sqlx::query("DELETE FROM mm_outbox WHERE status != 'pending' AND created_at < ?").bind(cutoff).execute(pool).await?.rows_affected())
}

// ------------------------------------------------------------------ conversation log and requests

#[derive(Debug, Clone)]
pub struct MessageRow {
    pub id: i64,
    pub direction: String,
    pub text: String,
    pub match_id: Option<String>,
    pub created_at: String,
    pub is_read: bool,
}

pub async fn add_message<'connection>(pool: impl sqlx::Executor<'connection, Database = sqlx::Sqlite>, profile_id: &str, direction: &str, text: &str, match_id: Option<&str>) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO mm_telegram_messages (profile_id, direction, text, match_id, created_at, is_read) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(profile_id).bind(direction).bind(text).bind(match_id).bind(now_str()).bind(direction == "out")
        .execute(pool).await?;
    Ok(())
}

/// Record an inbound message and, when it is the profile's first unread message, raise one inbox event. A burst of
/// messages from one person therefore produces a single push.
pub async fn add_inbound_message(pool: &SqlitePool, profile_id: &str, text: &str, match_id: Option<&str>) -> Result<(), sqlx::Error> {
    let mut connection = pool.acquire().await?;
    add_inbound_on(&mut connection, profile_id, text, match_id).await
}

/// The transaction form of [`add_inbound_message`].
pub async fn add_inbound_on(connection: &mut sqlx::SqliteConnection, profile_id: &str, text: &str, match_id: Option<&str>) -> Result<(), sqlx::Error> {
    let unread: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_telegram_messages WHERE profile_id = ? AND direction = 'in' AND is_read = 0")
        .bind(profile_id)
        .fetch_one(&mut *connection)
        .await?;
    add_message(&mut *connection, profile_id, "in", text, match_id).await?;
    if unread == 0 {
        crate::mm::inbox::record(&mut *connection, "message", profile_id, None).await?;
    }
    Ok(())
}

pub async fn messages(pool: &SqlitePool, profile_id: &str, limit: i64) -> Result<Vec<MessageRow>, sqlx::Error> {
    let rows = sqlx::query("SELECT id, direction, text, match_id, created_at, is_read FROM mm_telegram_messages WHERE profile_id = ? ORDER BY id DESC LIMIT ?")
        .bind(profile_id).bind(limit).fetch_all(pool).await?;
    Ok(rows.iter().map(|r| MessageRow { id: r.get("id"), direction: r.get("direction"), text: r.get("text"), match_id: r.get("match_id"), created_at: r.get("created_at"), is_read: r.get::<i64, _>("is_read") != 0 }).collect())
}

pub async fn mark_read(pool: &SqlitePool, profile_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE mm_telegram_messages SET is_read = 1 WHERE profile_id = ? AND is_read = 0").bind(profile_id).execute(pool).await?;
    Ok(())
}

pub async fn unread_counts(pool: &SqlitePool) -> Result<BTreeMap<String, i64>, sqlx::Error> {
    let rows = sqlx::query("SELECT profile_id, count(*) AS n FROM mm_telegram_messages WHERE direction = 'in' AND is_read = 0 GROUP BY profile_id").fetch_all(pool).await?;
    Ok(rows.iter().map(|r| (r.get::<String, _>("profile_id"), r.get::<i64, _>("n"))).collect())
}

/// Record a request unless an identical one is already open. Returns whether a new one was created.
pub async fn add_request(pool: &SqlitePool, profile_id: &str, kind: &str) -> Result<bool, sqlx::Error> {
    let open: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_data_requests WHERE profile_id = ? AND kind = ? AND status = 'open'").bind(profile_id).bind(kind).fetch_one(pool).await?;
    if open > 0 {
        return Ok(false);
    }
    let id = sqlx::query("INSERT INTO mm_data_requests (profile_id, kind, created_at) VALUES (?, ?, ?)").bind(profile_id).bind(kind).bind(now_str()).execute(pool).await?.last_insert_rowid();
    crate::mm::inbox::record(pool, "data_request", profile_id, Some(&id.to_string())).await?;
    Ok(true)
}

pub async fn open_requests(pool: &SqlitePool) -> Result<Vec<(i64, String, String, String)>, sqlx::Error> {
    let rows = sqlx::query("SELECT id, profile_id, kind, created_at FROM mm_data_requests WHERE status = 'open' ORDER BY id").fetch_all(pool).await?;
    Ok(rows.iter().map(|r| (r.get("id"), r.get("profile_id"), r.get("kind"), r.get("created_at"))).collect())
}

pub async fn resolve_request(pool: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE mm_data_requests SET status = 'done', resolved_at = ? WHERE id = ?").bind(now_str()).bind(id).execute(pool).await?;
    Ok(())
}
