//! Running the bot: long polling for updates, delivering the outbox, and sending reminders. Everything here
//! stops when the app closes: with long polling the bot only answers while Matchwise is running.

use super::api::{perform, BotInfo, TelegramApi, TgError};
use super::engine;
use super::notify;
use super::render;
use super::repo;
use super::status::{StatusKey, StatusPump};
use super::types::{Reply, Update};
use crate::mm::photo_repo::{self, PhotoRepo, PhotoStore, MAX_PHOTO_BYTES};
use crate::mm::repository::ORG;
use crate::runtime::metrics;
use matchmaking_core::Locale;
use serde::Serialize;
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub const MAX_ATTEMPTS: i64 = 5;
/// How long a button press waits for its handler before the bot answers "Working…" on its own.
const EARLY_ANSWER_AFTER: Duration = Duration::from_millis(1500);
/// Telegram clears a chat action after roughly five seconds, so it is renewed faster than that.
const CHAT_ACTION_RENEW: Duration = Duration::from_secs(4);
/// How often the worker tries to fetch one photo before marking it `failed`, so a broken file does not retry forever.
pub const MAX_PHOTO_ATTEMPTS: i64 = 3;
/// How many times a farewell is tried before its row is dropped. It carries no profile data, so a failed one is
/// simply abandoned rather than kept forever.
pub const MAX_FAREWELL_ATTEMPTS: i64 = 3;
/// Photos fetched per poll round. Keeps a backlog from holding up the next batch of messages.
const PHOTOS_PER_ROUND: i64 = 10;

/// The settings key that holds a bot's own username. The two bots are kept apart so the staff bot can never
/// overwrite the candidate bot's username, which every invite link is built from.
pub(crate) fn username_meta_key(bot: repo::Bot) -> &'static str {
    match bot {
        repo::Bot::Candidate => "telegram_bot_username",
        repo::Bot::Staff => "telegram_staff_bot_username",
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DownloadStats {
    pub stored: usize,
    pub duplicates: usize,
    pub failed: usize,
    pub deferred: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FlushStats {
    pub sent: usize,
    pub failed: usize,
    pub retried: usize,
    pub cancelled: usize,
    pub blocked: usize,
    pub rate_limited: usize,
}

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// Fetch the photos Telegram told us about but whose bytes we do not have yet.
///
/// A row only exists here because someone linked and agreed to the notice; the engine wrote it `pending`. Each
/// file is fetched, checked against the accepted formats by its bytes (never by its name or the type Telegram
/// claimed), and written where the profile's photos live. A transient failure is retried on a later round; after
/// [`MAX_PHOTO_ATTEMPTS`] the row is `failed`, which the UI shows instead of a broken image.
///
/// Nothing about a photo is logged: not its id, name, hash or Telegram path.
pub async fn download_pending_photos(pool: &SqlitePool, api: &dyn TelegramApi, store: &PhotoStore) -> Result<DownloadStats, String> {
    let mut stats = DownloadStats::default();
    let mut affected_acks: HashSet<i64> = HashSet::new();
    for photo in PhotoRepo::pending_downloads(pool, PHOTOS_PER_ROUND).await.map_err(err)? {
        let Some(file_id) = photo.telegram_file_id.as_deref() else {
            continue;
        };
        if let Some(ack) = photo.ack_message_id {
            affected_acks.insert(ack);
        }
        match fetch_photo(pool, api, store, &photo, file_id).await {
            Ok(Fetched::Stored) => stats.stored += 1,
            Ok(Fetched::Duplicate) => stats.duplicates += 1,
            // Telegram is throttling the whole bot: leave the rest of the queue for the next round.
            Err(TgError::RateLimited { .. }) | Err(TgError::Unauthorized) => {
                stats.deferred += 1;
                break;
            }
            Err(e) => {
                let attempt = PhotoRepo::record_download_failure(pool, &photo.profile_id, &photo.id, MAX_PHOTO_ATTEMPTS)
                    .await
                    .map_err(err)?;
                if attempt >= MAX_PHOTO_ATTEMPTS {
                    stats.failed += 1;
                    log::warn!("a Telegram photo could not be downloaded after {attempt} attempts: {}", e);
                } else {
                    stats.deferred += 1;
                    log::debug!("a Telegram photo download will be retried: {}", e);
                }
            }
        }
    }
    for ack in affected_acks {
        if let Err(error) = edit_photo_ack(pool, api, ack).await {
            log::debug!("could not edit a photo acknowledgment: {error}");
        }
    }
    Ok(stats)
}

/// Edit the one acknowledgment for an album or single photo once every photo sharing it has a terminal outcome.
/// While any photo is still pending the acknowledgment keeps saying "saving it now".
async fn edit_photo_ack(pool: &SqlitePool, api: &dyn TelegramApi, ack_message_id: i64) -> Result<(), String> {
    let (total, saved, failed, pending) = PhotoRepo::ack_counts(pool, ack_message_id).await.map_err(err)?;
    if total == 0 || pending > 0 {
        return Ok(());
    }
    let profile_id: Option<String> = sqlx::query_scalar(
        "SELECT profile_id FROM mm_profile_photos WHERE ack_message_id = ? AND org_id = ? LIMIT 1",
    )
    .bind(ack_message_id)
    .bind(ORG)
    .fetch_optional(pool)
    .await
    .map_err(err)?;
    let Some(profile_id) = profile_id else { return Ok(()) };
    let Some(link) = repo::link_by_profile(pool, &profile_id).await.map_err(err)? else {
        return Ok(());
    };
    let text = render::photo_ack_outcome(link.locale, saved as usize, failed as usize);
    if let Err(error) = api.edit_message_text(link.chat_id, ack_message_id, &text, None).await {
        log::debug!("could not edit a photo acknowledgment: {error}");
    }
    Ok(())
}

enum Fetched {
    Stored,
    /// The bytes repeat a photo the profile already has; the pending row is gone and no slot is used.
    Duplicate,
}

async fn fetch_photo(pool: &SqlitePool, api: &dyn TelegramApi, store: &PhotoStore, photo: &crate::mm::photo_repo::PhotoRow, file_id: &str) -> Result<Fetched, TgError> {
    let info = api.get_file(file_id).await?;
    if info.file_size.is_some_and(|n| n > MAX_PHOTO_BYTES as i64) {
        // Recorded as a failure rather than fetched and thrown away: the row still has to stop being `pending`.
        return Err(TgError::BadRequest("the file is larger than the 10 MB limit".into()));
    }
    let bytes = api.download_file(&info).await?;
    if bytes.len() as u64 > MAX_PHOTO_BYTES {
        return Err(TgError::BadRequest("the file is larger than the 10 MB limit".into()));
    }
    let Some((mime, _)) = photo_repo::image_kind(&bytes) else {
        return Err(TgError::BadRequest("the bytes are not a JPEG, PNG or WebP image".into()));
    };
    let digest = photo_repo::sha256_hex(&bytes);
    if PhotoRepo::hashes(pool, &photo.profile_id).await.map_err(|e| TgError::Other(e.to_string()))?.contains(&digest) {
        PhotoRepo::delete_pending(pool, &photo.profile_id, &photo.id).await.map_err(|e| TgError::Other(e.to_string()))?;
        return Ok(Fetched::Duplicate);
    }
    let file = store.save(&photo.profile_id, &bytes, mime).map_err(|e| TgError::Other(e.to_string()))?;
    match PhotoRepo::complete_download(pool, &photo.profile_id, &photo.id, &file, mime).await {
        Ok(true) => Ok(Fetched::Stored),
        // Another worker (or a delete) got there first. The row is no longer ours, so the file goes.
        Ok(false) => {
            let _ = store.remove(&photo.profile_id, &file.stored_name);
            Err(TgError::Other("the photo is no longer waiting to download".into()))
        }
        Err(e) => {
            let _ = store.remove(&photo.profile_id, &file.stored_name);
            Err(TgError::Other(e.to_string()))
        }
    }
}

/// Deliver the candidate bot's due outbox messages.
pub async fn flush_outbox(pool: &SqlitePool, api: &dyn TelegramApi, store: &PhotoStore) -> Result<FlushStats, String> {
    flush_outbox_bot(pool, repo::Bot::Candidate, api, store).await
}

/// Deliver due outbox messages for one bot. A person who is no longer reachable (unlinked, withdrew consent,
/// stopped notifications) never receives anything that was queued earlier: the message is cancelled instead.
/// A staff row has no profile: it goes straight to its chat.
pub async fn flush_outbox_bot(pool: &SqlitePool, bot: repo::Bot, api: &dyn TelegramApi, store: &PhotoStore) -> Result<FlushStats, String> {
    let mut stats = FlushStats::default();
    if bot == repo::Bot::Candidate {
        if let Err(error) = super::flow_undo::sweep(pool, store).await {
            log::warn!("Could not sweep candidate Undo records: {error}");
        }
        flush_onboarding_notices(pool, api, &mut stats).await?;
        if stats.rate_limited > 0 {
            return Ok(stats);
        }
    }
    for row in repo::due_bot(pool, bot, 20).await.map_err(err)? {
        if let Some(id) = row.match_id.as_deref() {
            let pair = crate::mm::match_repo::MatchRepo::get(pool, id).await.map_err(err)?;
            let allowed = match pair {
                Some(pair) => crate::mm::match_commands::require_opposite_gender(
                    pool, &pair.profile_a, &pair.profile_b, matchmaking_core::Locale::En,
                ).await.is_ok(),
                None => false,
            };
            if !allowed {
                repo::cancel(pool, row.id, "pair not allowed").await.map_err(err)?;
                stats.cancelled += 1;
                continue;
            }
        }
        if row.bot == repo::Bot::Staff {
            let Some(chat_id) = row.chat_id else {
                repo::cancel(pool, row.id, "staff row without a chat").await.map_err(err)?;
                stats.cancelled += 1;
                continue;
            };
            match api.send_message(chat_id, &row.text, row.keyboard.as_ref()).await {
                Ok(_) => {
                    repo::mark_sent(pool, row.id).await.map_err(err)?;
                    stats.sent += 1;
                }
                Err(TgError::Unauthorized) => return Err(TgError::Unauthorized.to_string()),
                Err(TgError::Forbidden) => {
                    repo::mark_failed(pool, row.id, "the chat blocked the bot", None).await.map_err(err)?;
                    stats.failed += 1;
                    stats.blocked += 1;
                }
                Err(TgError::RateLimited { retry_after_secs }) => {
                    repo::mark_failed(pool, row.id, "rate limited", Some(retry_after_secs as i64 + 1)).await.map_err(err)?;
                    stats.retried += 1;
                    stats.rate_limited += 1;
                    break;
                }
                Err(TgError::BadRequest(m)) => {
                    repo::mark_failed(pool, row.id, &m, None).await.map_err(err)?;
                    stats.failed += 1;
                }
                Err(e @ (TgError::Network(_) | TgError::Other(_) | TgError::Conflict)) => {
                    if row.attempts + 1 >= MAX_ATTEMPTS {
                        repo::mark_failed(pool, row.id, &e.to_string(), None).await.map_err(err)?;
                        stats.failed += 1;
                    } else {
                        let backoff = 30i64 * (1i64 << row.attempts.min(6));
                        repo::mark_failed(pool, row.id, &e.to_string(), Some(backoff)).await.map_err(err)?;
                        stats.retried += 1;
                    }
                }
            }
            continue;
        }
        let profile_id = row.profile_id.clone().unwrap_or_default();
        let expected = match row.kind.as_str() {
            "both_interested" | "chat_extended" => Some("open"),
            "chat_awaiting_payment" => Some("awaiting_payment"),
            "chat_contacts" => Some("shared"),
            _ => None,
        };
        if let Some(expected) = expected {
            let current: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM mm_match_chats c JOIN mm_matches m ON m.id=c.match_id WHERE c.match_id=? AND c.status=? AND (c.status!='open' OR c.window_until>?) AND m.hidden=0 AND m.hold_reason IS NULL)")
                .bind(row.match_id.as_deref()).bind(expected).bind(chrono::Utc::now().timestamp()).fetch_one(pool).await.map_err(err)?;
            if !current {
                repo::cancel(pool, row.id, "introduction chat changed").await.map_err(err)?;
                stats.cancelled += 1;
                continue;
            }
        }
        if row.actor.starts_with("agent:") {
            let policy = crate::mm::autonomy_repo::AutonomyRepo::load_policy(pool).await.map_err(err)?;
            if policy.paused || crate::mm::autonomy::ai_gate(pool).await? != matchmaking_core::autonomy::AiGate::Open {
                continue;
            }
            let current = match row.match_id.as_deref() {
                Some(id) => crate::mm::match_repo::MatchRepo::get(pool, id).await.map_err(err)?,
                None => None,
            };
            let waiting = if row.kind == "request_info" {
                super::agent_message::info_delivery_allowed(pool, &profile_id, row.id, &row.text).await?
            } else if row.kind == "agent_message" {
                if let Some(id) = row.match_id.as_deref() {
                    super::agent_message::delivery_allowed(pool, &profile_id, id, &row.text).await?
                } else { false }
            } else if matches!(row.kind.as_str(), "profile_reminder" | "intro_reminder") {
                super::follow_up::still_eligible(pool, &profile_id, row.match_id.as_deref()).await?
            } else { current.is_some_and(|m| !m.hidden && m.hold_reason.is_none()
                && m.status == matchmaking_core::MatchStatus::IntroductionProposed
                && ((m.profile_a == profile_id && m.a_response == matchmaking_core::Interest::Unknown)
                    || (m.profile_b == profile_id && m.b_response == matchmaking_core::Interest::Unknown))) };
            if !waiting {
                repo::cancel(pool, row.id, "candidate no longer awaiting this message").await.map_err(err)?;
                if row.kind == "request_info" { super::agent_message::clear_info(pool, row.id).await?; }
                stats.cancelled += 1;
                continue;
            }
        }
        let link = repo::link_by_profile(pool, &profile_id).await.map_err(err)?.filter(|l| l.consented &&
            if row.kind == "direct_reply" { row.chat_id == Some(l.chat_id) }
            else { l.notifications_enabled || row.kind == "chat_contacts" });
        let Some(link) = link else {
            repo::cancel(pool, row.id, "recipient not reachable").await.map_err(err)?;
            if row.kind == "request_info" { super::agent_message::clear_info(pool, row.id).await?; }
            stats.cancelled += 1;
            continue;
        };
        // Introduction cards carry the candidate's photos, delivered before the text. A retry never sends them twice.
        if !row.media.is_empty() && row.media_sent_at.is_none() {
            match queued_photos(pool, api, store, link.chat_id, &row.media, row.attempts).await {
                Ok(PhotoOutcome::Sent) => repo::mark_media_sent(pool, row.id).await.map_err(err)?,
                Ok(PhotoOutcome::Waiting) => {
                    repo::mark_failed(pool, row.id, "waiting for photos", Some(600)).await.map_err(err)?;
                    stats.retried += 1;
                    continue;
                }
                Err(TgError::Unauthorized) => return Err(TgError::Unauthorized.to_string()),
                Err(TgError::Forbidden) => {
                    repo::mark_failed(pool, row.id, "the person blocked the bot", None).await.map_err(err)?;
                    repo::set_notifications(pool, &profile_id, false).await.map_err(err)?;
                    stats.failed += 1;
                    stats.blocked += 1;
                    continue;
                }
                Err(TgError::RateLimited { retry_after_secs }) => {
                    repo::mark_failed(pool, row.id, "rate limited", Some(retry_after_secs as i64 + 1)).await.map_err(err)?;
                    stats.retried += 1;
                    stats.rate_limited += 1;
                    break;
                }
                Err(e) => {
                    repo::mark_failed(pool, row.id, &e.to_string(), Some(300)).await.map_err(err)?;
                    stats.retried += 1;
                    continue;
                }
            }
        }
        match api.send_message(link.chat_id, &row.text, row.keyboard.as_ref()).await {
            Ok(_) => {
                repo::mark_sent(pool, row.id).await.map_err(err)?;
                stats.sent += 1;
            }
            Err(TgError::Unauthorized) => return Err(TgError::Unauthorized.to_string()),
            Err(TgError::Forbidden) => {
                // The person blocked the bot: stop trying and stop queueing for them.
                repo::mark_failed(pool, row.id, "the person blocked the bot", None).await.map_err(err)?;
                repo::set_notifications(pool, &profile_id, false).await.map_err(err)?;
                stats.failed += 1;
                stats.blocked += 1;
            }
            Err(TgError::RateLimited { retry_after_secs }) => {
                repo::mark_failed(pool, row.id, "rate limited", Some(retry_after_secs as i64 + 1)).await.map_err(err)?;
                stats.retried += 1;
                stats.rate_limited += 1;
                break; // the whole bot is being throttled: try again on the next round
            }
            Err(TgError::BadRequest(m)) => {
                repo::mark_failed(pool, row.id, &m, None).await.map_err(err)?;
                stats.failed += 1;
            }
            Err(e @ (TgError::Network(_) | TgError::Other(_) | TgError::Conflict)) => {
                if row.attempts + 1 >= MAX_ATTEMPTS {
                    repo::mark_failed(pool, row.id, &e.to_string(), None).await.map_err(err)?;
                    stats.failed += 1;
                } else {
                    let backoff = 30i64 * (1i64 << row.attempts.min(6));
                    repo::mark_failed(pool, row.id, &e.to_string(), Some(backoff)).await.map_err(err)?;
                    stats.retried += 1;
                }
            }
        }
        if row.kind == "request_info" {
            let failed: bool = sqlx::query_scalar("SELECT status='failed' FROM mm_outbox WHERE id=?")
                .bind(row.id).fetch_one(pool).await.map_err(err)?;
            if failed { super::agent_message::clear_info(pool, row.id).await?; }
        }
    }
    Ok(stats)
}

async fn flush_onboarding_notices(pool: &SqlitePool, api: &dyn TelegramApi, stats: &mut FlushStats) -> Result<(), String> {
    let rows: Vec<(i64, String, i64)> = sqlx::query_as(
        "SELECT n.chat_id, n.decision, n.attempts FROM mm_onboarding_notices n
         JOIN mm_onboarding_sessions s ON s.chat_id = n.chat_id AND s.state = n.decision
         WHERE n.status = 'pending' AND n.next_attempt_at <= ?
         AND NOT EXISTS (SELECT 1 FROM mm_telegram_links l WHERE l.chat_id = n.chat_id)
         ORDER BY n.next_attempt_at LIMIT 20",
    ).bind(repo::now_str()).fetch_all(pool).await.map_err(err)?;
    for (chat_id, decision, attempts) in rows {
        if super::registration::is_blocked(pool, chat_id).await? {
            continue;
        }
        let locale = super::registration::onboarding_locale(pool, chat_id, None).await?;
        let (status, delay, limited) = match api.send_message(chat_id, super::registration::identity_decision_text(&decision, locale), None).await {
            Ok(_) => { stats.sent += 1; ("sent", 0, false) }
            Err(TgError::Unauthorized) => return Err(TgError::Unauthorized.to_string()),
            Err(TgError::RateLimited { retry_after_secs }) => {
                stats.rate_limited += 1;
                stats.retried += 1;
                ("pending", retry_after_secs.min(86_400) as i64 + 1, true)
            }
            Err(TgError::Forbidden) => { stats.blocked += 1; stats.failed += 1; ("failed", 0, false) }
            Err(TgError::BadRequest(_)) => { stats.failed += 1; ("failed", 0, false) }
            Err(_) if attempts + 1 >= MAX_ATTEMPTS => { stats.failed += 1; ("failed", 0, false) }
            Err(_) => { stats.retried += 1; ("pending", 30 * (1_i64 << attempts.min(6)), false) }
        };
        let now = repo::now_str();
        let due = (chrono::Utc::now() + chrono::Duration::seconds(delay)).to_rfc3339();
        let mut tx = pool.begin().await.map_err(err)?;
        let changed = sqlx::query("UPDATE mm_onboarding_notices SET status = ?, next_attempt_at = ?, attempts = attempts + 1 WHERE chat_id = ? AND decision = ? AND status = 'pending'")
            .bind(status).bind(due).bind(chat_id).bind(&decision).execute(&mut *tx).await.map_err(err)?;
        if status == "failed" && changed.rows_affected() > 0 {
            sqlx::query("INSERT INTO mm_activity (audience, kind, dedupe_key, delivery_state, created_at, updated_at)
                VALUES ('staff', 'delivery_failed', ?, 'failed', ?, ?) ON CONFLICT(dedupe_key) DO NOTHING")
                .bind(format!("onboarding-notice:{chat_id}:{now}")).bind(&now).bind(&now).execute(&mut *tx).await.map_err(err)?;
        }
        tx.commit().await.map_err(err)?;
        if limited { break; }
    }
    Ok(())
}

/// Send the queued farewells ("your data has been deleted"). They are separate from the outbox because the profile
/// they belong to has already been erased. A row is deleted once it is sent, when the chat has blocked the bot, or
/// after [`MAX_FAREWELL_ATTEMPTS`] failures.
pub async fn send_farewells(pool: &SqlitePool, api: &dyn TelegramApi) -> Result<usize, String> {
    let rows: Vec<(i64, i64, String, i64)> =
        sqlx::query_as("SELECT id, chat_id, locale, attempts FROM mm_candidate_farewells ORDER BY id LIMIT 20")
            .fetch_all(pool)
            .await
            .map_err(err)?;
    let mut sent = 0;
    for (id, chat_id, locale, attempts) in rows {
        let loc = Locale::parse_or_default(&locale);
        match api.send_message(chat_id, &render::farewell_text(loc), None).await {
            Ok(_) => {
                sqlx::query("DELETE FROM mm_candidate_farewells WHERE id = ?").bind(id).execute(pool).await.map_err(err)?;
                sent += 1;
            }
            Err(TgError::Unauthorized) => return Err(TgError::Unauthorized.to_string()),
            // The chat is gone or blocked the bot: nothing more can be delivered.
            Err(TgError::Forbidden) | Err(TgError::BadRequest(_)) => {
                sqlx::query("DELETE FROM mm_candidate_farewells WHERE id = ?").bind(id).execute(pool).await.map_err(err)?;
            }
            Err(TgError::RateLimited { .. }) => break,
            Err(_) => {
                if attempts + 1 >= MAX_FAREWELL_ATTEMPTS {
                    sqlx::query("DELETE FROM mm_candidate_farewells WHERE id = ?").bind(id).execute(pool).await.map_err(err)?;
                } else {
                    sqlx::query("UPDATE mm_candidate_farewells SET attempts = attempts + 1 WHERE id = ?")
                        .bind(id)
                        .execute(pool)
                        .await
                        .map_err(err)?;
                }
            }
        }
    }
    Ok(sent)
}

enum PhotoOutcome {
    Sent,
    Waiting,
}

/// Send the photos queued with an outbox message. While any photo is still downloading we wait (up to six
/// ten-minute retries) so the card and its photos stay together; after that the ready photos go out alone.
async fn queued_photos(
    pool: &SqlitePool,
    api: &dyn TelegramApi,
    store: &PhotoStore,
    chat_id: i64,
    ids: &[String],
    attempts: i64,
) -> Result<PhotoOutcome, TgError> {
    let mut photos = Vec::new();
    for id in ids {
        if let Some(photo) = PhotoRepo::get_by_id(pool, id).await.map_err(|e| TgError::Other(e.to_string()))? {
            photos.push(photo);
        }
    }
    let pending = photos.iter().any(|p| p.status == "pending");
    if pending && attempts < 6 {
        return Ok(PhotoOutcome::Waiting);
    }
    let ready: Vec<_> = photos.into_iter().filter(|p| p.status == "ready").collect();
    send_photos(api, store, chat_id, &ready).await?;
    Ok(PhotoOutcome::Sent)
}

async fn send_photos(api: &dyn TelegramApi, store: &PhotoStore, chat_id: i64, photos: &[crate::mm::photo_repo::PhotoRow]) -> Result<(), TgError> {
    if photos.is_empty() {
        return Ok(());
    }
    if photos.len() == 1 {
        return send_one_photo(api, store, chat_id, &photos[0]).await;
    }
    if photos.len() <= 10 && photos.iter().all(|p| p.telegram_file_id.is_some()) {
        let ids: Vec<String> = photos.iter().filter_map(|p| p.telegram_file_id.clone()).collect();
        return api.send_media_group(chat_id, &ids).await;
    }
    // A mixed or uploaded album goes out as separate photos; Telegram only accepts an album of known file ids.
    for photo in photos.iter().take(10) {
        send_one_photo(api, store, chat_id, photo).await?;
    }
    Ok(())
}

async fn send_one_photo(api: &dyn TelegramApi, store: &PhotoStore, chat_id: i64, photo: &crate::mm::photo_repo::PhotoRow) -> Result<(), TgError> {
    if let Some(file_id) = &photo.telegram_file_id {
        return api.send_photo(chat_id, file_id).await;
    }
    let Some(name) = &photo.stored_name else { return Ok(()) };
    let Some(path) = store.path_for(&photo.profile_id, name) else { return Ok(()) };
    let Ok(bytes) = tokio::fs::read(&path).await else { return Ok(()) };
    api.send_photo_bytes(chat_id, bytes, &photo.mime).await
}

#[derive(Clone)]
pub(crate) struct Ctx {
    pub status: Arc<Mutex<RuntimeStatus>>,
    pub admin_chat_id: i64,
    pub state: SharedState,
    pub store: PhotoStore,
    /// Which bot this run belongs to. Staff updates are dispatched to the staff engine.
    pub bot: repo::Bot,
    /// Present only for the staff bot: the allowlist, refusal rate-limit and reload handle.
    pub staff: Option<Arc<crate::staff::StaffRuntime>>,
    /// Present only for the staff bot: the durable job runner slow actions are handed to.
    pub jobs: Option<Arc<crate::staff::jobs::JobRunner>>,
    /// Paces in-place status edits (intake receipts, batch summaries). Absent in tests that do not need it.
    pub pump: Option<StatusPump>,
}

/// Handle one update at most once. The update is claimed in `mm_telegram_updates` first and marked done as soon as
/// the handler has returned and before any reply goes out: a crash while handling replays the handler (nothing was
/// sent yet), a crash while replying never replays, so nobody receives a reply twice. Err means the ledger itself
/// failed and the update must not be skipped.
pub(crate) async fn process_update(pool: &SqlitePool, api: &dyn TelegramApi, update: Update, ctx: &Ctx) -> Result<(), String> {
    let id = update.update_id;
    match repo::claim_update_bot(pool, ctx.bot, id).await.map_err(err)? {
        repo::Claim::Done => {
            log::debug!("update {id} was already handled; skipped");
            return Ok(());
        }
        repo::Claim::Fresh | repo::Claim::Retry => {}
    }
    // Phase 0 measurement: time this update from receipt to its first successful Telegram call, and note a repeat
    // press of the same button before the handler starts. Nothing here changes what the bot sends.
    let started = Instant::now();
    let from_person = is_person_update(&update);
    if from_person {
        metrics::inc_telegram_person_update(ctx.bot.as_str());
    }
    let callback = update.callback_query.as_ref().and_then(|c| c.data.as_ref().map(|d| (c.from.id, d.clone())));
    if let Some((chat_id, data)) = &callback {
        if press_is_repeat(ctx.bot, *chat_id, data) {
            metrics::inc_telegram_repeat_press(ctx.bot.as_str());
        }
    }
    let chat = update.message.as_ref().map(|m| m.chat.id).or_else(|| update.callback_query.as_ref().map(|c| c.from.id));
    // A button press must be answered quickly. Telegram allows only one answer per press and shows the person a
    // spinner until it arrives, so a handler that is still working after [`EARLY_ANSWER_AFTER`] gets a "Working…"
    // toast and a renewed chat action, and the handler's own answer is dropped later.
    let callback_id = update.callback_query.as_ref().map(|c| c.id.clone());
    let callback_chat = update.callback_query.as_ref().map(|c| c.from.id);
    let photo = update.message.as_ref().is_some_and(|message| message.photo.is_some() || message.document.as_ref().and_then(|document| document.mime_type.as_deref()).is_some_and(|mime| mime.starts_with("image/")));
    let contact = update.message.as_ref().is_some_and(|message| message.contact.is_some());
    if ctx.bot == repo::Bot::Candidate && from_person && !contact {
        if let Some(chat_id) = chat {
            if let Err(error) = clear_legacy_phone_keyboard(pool, api, chat_id).await {
                log::debug!("Could not clear a legacy phone keyboard: {error}");
            }
        }
    }
    let handler = || async {
        if let Some(post) = &update.channel_post {
            // Only the staff bot can be an admin of an allowlisted channel; other bots ignore channel posts.
            if ctx.bot == repo::Bot::Staff {
                crate::intake::live::handle_channel_post(pool, ctx, post).await.map_err(super::user_error::UserError::from)
            } else {
                Ok(vec![])
            }
        } else if ctx.bot == repo::Bot::Staff {
            crate::staff::engine::handle_update(pool, &update, ctx).await.map_err(super::user_error::UserError::from)
        } else {
            match super::admin::intercept(pool, &update, ctx).await {
                Some(replies) => Ok(replies),
                None => engine::handle_update_with_store(pool, update.clone(), Some(&ctx.store)).await,
            }
        }
    };
    let handler = async {
        for delay in [200, 500, 1000] {
            match handler().await {
                Err(error) if error.retry_busy() => tokio::time::sleep(Duration::from_millis(delay)).await,
                result => return result,
            }
        }
        handler().await
    };
    let (handled, early_answered) = match (callback_id.as_ref(), callback_chat) {
        (Some(callback), Some(chat_id)) => {
            let working = async { render::working_text(error_locale(pool, ctx, chat_id).await) };
            answer_early_or_await(api, chat_id, callback, working, handler, ctx.bot, started).await
        }
        _ => (handler.await, false),
    };
    let successful_handler = handled.is_ok();
    let language_change = if ctx.bot == repo::Bot::Candidate && successful_handler {
        update.callback_query.as_ref().and_then(|query| {
            let chat_id = query.from.id;
            if query.from.is_bot || query.message.as_ref().is_some_and(|message| message.chat.kind != "private" || message.chat.id != chat_id) {
                return None;
            }
            let chosen = match super::callback::Callback::parse(query.data.as_deref()?)? {
                super::callback::Callback::Language(locale) => Some(locale),
                super::callback::Callback::Registration(action) => action.strip_prefix("lang:").and_then(matchmaking_core::Locale::parse),
                _ => None,
            }?;
            Some((chat_id, chosen))
        })
    } else {
        None
    };
    let replies = match handled {
        Ok(r) => r,
        Err(error) => {
            if from_person {
                error.record_metrics();
            }
            let reference = super::user_error::reference_id(id);
            log::error!("Telegram update failed (ref {reference}): {}", error.detail());
            let mut replies = Vec::new();
            if let Some(callback_id) = callback_id.as_ref() {
                replies.push(Reply::AnswerCallback { id: callback_id.clone(), text: None });
            }
            if let Some(chat_id) = chat {
                let locale = error_locale(pool, ctx, chat_id).await;
                let reply = if ctx.bot == repo::Bot::Staff {
                    crate::staff::render::error_reply(chat_id, locale, &reference)
                } else if photo {
                    Reply::with_keyboard(chat_id, format!("{}\n{} {reference}", render::photo_save_error(locale), locale.pick("Ref", "کد پیگیری")),
                        vec![vec![super::types::button(locale.pick("Open menu", "باز کردن منو"), "home:menu")]])
                } else {
                    error.reply(chat_id, locale, &reference, callback.as_ref().map(|(_, data)| data.as_str()))
                };
                replies.push(reply);
            }
            replies
        }
    };
    repo::finish_update_bot(pool, ctx.bot, id).await.map_err(err)?;
    let mut first_response = early_answered;
    let mut answered = false;
    let mut removed_delivered = false;
    for (index, r) in replies.iter().enumerate() {
        // Telegram accepts only one answer per press; the early "Working…" already spent it.
        if early_answered && matches!(r, Reply::AnswerCallback { .. }) {
            continue;
        }
        let delivered = deliver_reply_with_retry(pool, api, r, ctx, Some((id, index))).await;
        removed_delivered |= delivered && matches!(r, Reply::RemoveKeyboard { .. });
        if delivered && ctx.bot == repo::Bot::Candidate {
            if let Reply::RemoveKeyboard { chat_id, .. } = r {
                if let Err(error) = mark_phone_keyboard_cleared(pool, *chat_id).await {
                    log::debug!("Could not record phone keyboard cleanup: {error}");
                }
            }
        }
        if delivered && !first_response {
            first_response = true;
            metrics::observe_telegram_first_response(ctx.bot.as_str(), started.elapsed().as_secs_f64());
        }
        if delivered && callback.is_some() && !answered && matches!(r, Reply::AnswerCallback { .. }) {
            answered = true;
            metrics::observe_telegram_button_answer(ctx.bot.as_str(), started.elapsed().as_secs_f64());
        }
    }
    let mut synced_candidate_commands = false;
    if let Some(chat_id) = chat.filter(|chat_id| successful_handler && from_person && (
        update.message.as_ref().is_some_and(|msg| msg.from.as_ref().is_some_and(|user| user.id == *chat_id)) ||
        update.callback_query.as_ref().is_some_and(|cb| !cb.from.is_bot && cb.message.as_ref().is_some_and(|msg| msg.chat.id == *chat_id))
    )) {
        let removed = replies.iter().any(|reply| matches!(reply, Reply::RemoveKeyboard { .. }));
        if removed_delivered {
            super::bottom_menu::invalidate(pool, ctx.bot, chat_id).await;
            if ctx.bot == repo::Bot::Staff {
                let _ = api.set_chat_commands(chat_id, &[]).await;
            }
        }
        let menu = match ctx.bot {
            repo::Bot::Candidate => match repo::link_by_chat(pool, chat_id).await {
                Ok(Some(link)) if link.consented
                    && matches!(super::registration::is_blocked(pool, chat_id).await, Ok(false))
                    && matches!(super::registration::active(pool, chat_id).await, Ok(false)) =>
                    Some((link.locale, super::bottom_menu::CANDIDATE.iter().collect())),
                _ => None,
            },
            repo::Bot::Staff => ctx.staff.as_ref().and_then(|staff| staff.role_of(chat_id))
                .map(|role| (matchmaking_core::Locale::Fa, crate::staff::menu::entries(role).collect())),
        };
        if let Some((mut locale, entries)) = menu {
            if ctx.bot == repo::Bot::Staff {
                locale = crate::staff::state::locale(pool, chat_id).await.unwrap_or(locale);
            }
            let force = removed || update.message.as_ref().and_then(|msg| msg.text.as_deref())
                .and_then(engine::parse_command).is_some_and(|(cmd, _)| matches!(cmd.as_str(), "start" | "menu"));
            if let Err(error) = super::bottom_menu::refresh(pool, api, ctx.bot, chat_id, locale, entries, force).await {
                log::debug!("Could not refresh Telegram navigation: {error}");
            }
            synced_candidate_commands = ctx.bot == repo::Bot::Candidate;
        }
    }
    if let Some((chat_id, chosen)) = language_change.filter(|_| !synced_candidate_commands) {
        let linked = repo::link_by_chat(pool, chat_id).await.ok().flatten();
        let stored = match linked {
            Some(link) => Some(link.locale),
            None => super::registration::onboarding_locale(pool, chat_id, None).await.ok(),
        };
        if stored == Some(chosen) {
            if let Err(error) = api.set_chat_commands(chat_id, &super::api::candidate_commands(chosen)).await {
                log::debug!("Could not update candidate chat commands: {error}");
            }
        }
    }
    if from_person && !first_response {
        metrics::inc_telegram_silent_update(ctx.bot.as_str());
    }
    if let Some((chat_id, data)) = &callback {
        press_finished(ctx.bot, *chat_id, data);
    }
    Ok(())
}

pub(super) async fn clear_legacy_phone_keyboards(pool: &SqlitePool, api: &dyn TelegramApi) -> Result<(), String> {
    let chats: Vec<i64> = sqlx::query_scalar("SELECT chat_id FROM mm_onboarding_sessions WHERE state = 'contact' AND keyboard_cleared = 0")
        .fetch_all(pool).await.map_err(err)?;
    for chat_id in chats {
        clear_legacy_phone_keyboard(pool, api, chat_id).await?;
    }
    Ok(())
}

async fn clear_legacy_phone_keyboard(pool: &SqlitePool, api: &dyn TelegramApi, chat_id: i64) -> Result<(), String> {
    let pending: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM mm_onboarding_sessions WHERE chat_id = ? AND state = 'contact' AND keyboard_cleared = 0)")
        .bind(chat_id).fetch_one(pool).await.map_err(err)?;
    if pending {
        let locale = super::registration::onboarding_locale(pool, chat_id, None).await?;
        let text = locale.pick("Type your phone number, or send /menu to continue.", "شماره تلفن خود را وارد کنید، یا برای ادامه این دستور را بفرستید:\n/menu");
        if api.send_remove_keyboard(chat_id, text).await.is_ok() {
            mark_phone_keyboard_cleared(pool, chat_id).await.map_err(err)?;
        }
    }
    Ok(())
}

async fn mark_phone_keyboard_cleared(pool: &SqlitePool, chat_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE mm_onboarding_sessions SET keyboard_cleared = 1 WHERE chat_id = ? AND keyboard_cleared = 0")
        .bind(chat_id).execute(pool).await?;
    Ok(())
}

/// Whether an update came from a person in a private chat, which is the only kind this bot is expected to answer.
fn is_person_update(update: &Update) -> bool {
    if let Some(message) = &update.message {
        return message.from.as_ref().is_some_and(|user| !user.is_bot) && message.chat.kind == "private";
    }
    if let Some(callback) = &update.callback_query {
        return callback.message.as_ref().map_or(true, |message| message.chat.kind == "private");
    }
    false
}

/// Run a handler next to a short timer. When the button press has not been answered after [`EARLY_ANSWER_AFTER`],
/// answer it "Working…", start a chat action and keep renewing it until the handler finishes. `early_answered` is
/// true only when the toast actually went out, so the caller can drop the handler's own `AnswerCallback` later.
///
/// `working` is a future rather than a string so the (cheap but database-backed) locale lookup runs only when the
/// timer actually fires; a fast handler never pays for it.
pub(super) async fn answer_early_or_await<F, W>(
    api: &dyn TelegramApi,
    chat_id: i64,
    callback_id: &str,
    working: W,
    handler: F,
    bot: repo::Bot,
    started: Instant,
) -> (F::Output, bool)
where
    F: std::future::Future,
    W: std::future::Future<Output = String>,
{
    let mut handler = Box::pin(handler);
    match tokio::time::timeout(EARLY_ANSWER_AFTER, &mut handler).await {
        Ok(result) => (result, false),
        Err(_) => {
            let early_answered = api.answer_callback(callback_id, Some(&working.await)).await.is_ok();
            if early_answered {
                metrics::observe_telegram_first_response(bot.as_str(), started.elapsed().as_secs_f64());
                metrics::observe_telegram_button_answer(bot.as_str(), started.elapsed().as_secs_f64());
            }
            // Telegram shows the chat action for about five seconds, so renew it while the handler runs.
            let _ = api.send_chat_action(chat_id, "typing").await;
            loop {
                match tokio::time::timeout(CHAT_ACTION_RENEW, &mut handler).await {
                    Ok(result) => return (result, early_answered),
                    Err(_) => {
                        let _ = api.send_chat_action(chat_id, "typing").await;
                    }
                }
            }
        }
    }
}

/// When each `(bot, chat, callback data)` press was last handled. Only presses from the last ten seconds are kept,
/// and the map holds nothing beyond the callback data Telegram already sent us.
fn press_times() -> &'static Mutex<HashMap<(String, i64, String), Instant>> {
    static PRESS_TIMES: OnceLock<Mutex<HashMap<(String, i64, String), Instant>>> = OnceLock::new();
    PRESS_TIMES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn press_key(bot: repo::Bot, chat_id: i64, data: &str) -> (String, i64, String) {
    (bot.as_str().to_string(), chat_id, data.to_string())
}

/// True when the same button was handled in this chat within the last ten seconds. A press that arrives while a
/// slow handler runs is only fetched after it finishes, so the previous handler's completion time is the signal.
fn press_is_repeat(bot: repo::Bot, chat_id: i64, data: &str) -> bool {
    let Ok(mut times) = press_times().lock() else { return false };
    let now = Instant::now();
    times.retain(|_, at| now.duration_since(*at) < Duration::from_secs(10));
    times.contains_key(&press_key(bot, chat_id, data))
}

fn press_finished(bot: repo::Bot, chat_id: i64, data: &str) {
    if let Ok(mut times) = press_times().lock() {
        times.insert(press_key(bot, chat_id, data), Instant::now());
    }
}

/// The locale to answer a failed update in, best-effort: the staff chat's stored locale, else the candidate link's,
/// else Persian.
async fn error_locale(pool: &SqlitePool, ctx: &Ctx, chat: i64) -> Locale {
    if ctx.bot == repo::Bot::Staff {
        if let Ok(loc) = crate::staff::state::locale(pool, chat).await {
            return loc;
        }
    } else if let Ok(Some(link)) = repo::link_by_chat(pool, chat).await {
        return link.locale;
    } else if let Ok(locale) = super::registration::onboarding_locale(pool, chat, None).await {
        return locale;
    }
    Locale::Fa
}

/// Deliver one reply. Returns whether at least one Telegram call for it succeeded, which the caller uses to measure
/// first-response latency and to count a person's update that ended with no response at all.
pub(crate) async fn deliver_reply(pool: &SqlitePool, api: &dyn TelegramApi, reply: &Reply, ctx: &Ctx) -> bool {
    deliver_reply_with_retry(pool, api, reply, ctx, None).await
}

async fn deliver_reply_with_retry(pool: &SqlitePool, api: &dyn TelegramApi, reply: &Reply, ctx: &Ctx, key: Option<(i64, usize)>) -> bool {
    if let Reply::Menu { chat_id, message_id, text, keyboard } = reply {
        let text = render::fit_html(text, render::MAX_MESSAGE_CHARS);
        if let Some(id) = message_id {
            match api.edit_message_text(*chat_id, *id, &text, Some(keyboard)).await {
                Ok(()) => return true,
                Err(TgError::BadRequest(message)) if message.to_ascii_lowercase().contains("message is not modified") => return true,
                Err(e) => {
                    // The stored menu may have been deleted, or can no longer be edited. Send a fresh one so the
                    // chat is never left without a response, and remember its id for the next in-place edit.
                    log::debug!("could not edit the staff menu: {e}; sending a new one");
                    return match api.send_message(*chat_id, &text, Some(keyboard)).await {
                        Ok(new_id) => {
                            if ctx.bot == repo::Bot::Staff {
                                let _ = crate::staff::state::set_menu_message(pool, *chat_id, new_id).await;
                            }
                            true
                        }
                        Err(e) => {
                            log::warn!("could not send the staff menu: {e}");
                            false
                        }
                    };
                }
            }
        } else {
            return match api.send_message(*chat_id, &text, Some(keyboard)).await {
                Ok(id) => {
                    if ctx.bot == repo::Bot::Staff {
                        let _ = crate::staff::state::set_menu_message(pool, *chat_id, id).await;
                    }
                    true
                }
                Err(e) => {
                    log::warn!("could not send the staff menu: {e}");
                    false
                }
            };
        }
    }
    if let Reply::Receipt { chat_id, queue_id, message_id, text, keyboard, final_: _ } = reply {
        if let Some(pump) = &ctx.pump {
            let Ok(Some(row)) = crate::intake::repo::get(pool, *queue_id).await else { return false };
            let loc = crate::staff::state::locale(pool, *chat_id).await.unwrap_or(Locale::Fa);
            let max = ctx.staff.as_deref().map(crate::staff::settings::current_config).map_or(3, |config| config.intake.max_attempts);
            let (text, keyboard, final_) = crate::intake::receipt::render(pool, &row, loc, max, None).await;
            pump.set_revision(StatusKey::Receipt(*queue_id), *chat_id, row.receipt_message_id, text, keyboard, final_, Some(row.receipt_revision));
            return true;
        }
        return match message_id {
            Some(id) => match api.edit_message_text(*chat_id, *id, text, keyboard.as_ref()).await {
                Ok(()) => true,
                Err(e) => {
                    log::debug!("could not edit an intake receipt: {e}");
                    false
                }
            },
            None => match api.send_message(*chat_id, text, keyboard.as_ref()).await {
                Ok(id) => {
                    let _ = crate::intake::repo::set_receipt(pool, *queue_id, id).await;
                    true
                }
                Err(e) => {
                    log::warn!("could not send an intake receipt: {e}");
                    false
                }
            },
        };
    }
    if let Reply::BatchReceipt { chat_id, key_prefix, text, keyboard, final_: _ } = reply {
        return match api.send_message(*chat_id, text, keyboard.as_ref()).await {
            Ok(id) => {
                let _ = crate::intake::repo::set_receipt_for_prefix(pool, key_prefix, id).await;
                true
            }
            Err(e) => {
                log::warn!("could not send a batch summary: {e}");
                false
            }
        };
    }
    if let Reply::PhotoAck { chat_id, media_group_id, photo_ids, text } = reply {
        let text = render::fit_html(text, render::MAX_MESSAGE_CHARS);
        return match api.send_message(*chat_id, &text, None).await {
            Ok(id) => {
                for photo_id in photo_ids {
                    let _ = crate::mm::photo_repo::PhotoRepo::set_ack_message_id(pool, photo_id, id).await;
                }
                if let Some(group) = media_group_id {
                    repo::remember_album_ack(*chat_id, group, id);
                }
                true
            }
            Err(e) => {
                log::warn!("could not send a photo acknowledgment: {e}");
                false
            }
        };
    }
    if let Reply::JobStatus { chat_id, job_id, text, keyboard } = reply {
        let text = render::fit_html(text, render::MAX_MESSAGE_CHARS);
        let job = crate::staff::jobs::get(pool, *job_id).await.ok().flatten();
        if let (Some(pump), Some(job)) = (&ctx.pump, &job) {
            crate::staff::jobs::publish(pump, job);
            return true;
        }
        let existing = job.and_then(|j| j.message_id);
        let id = match existing {
            Some(id) => match api.edit_message_text(*chat_id, id, &text, keyboard.as_ref()).await {
                Ok(()) => Some(id),
                Err(e) => {
                    log::debug!("could not edit a job status message: {e}; sending a new one");
                    match api.send_message(*chat_id, &text, keyboard.as_ref()).await {
                        Ok(new_id) => {
                            let _ = crate::staff::jobs::set_message_id(pool, *job_id, new_id).await;
                            Some(new_id)
                        }
                        Err(e) => {
                            log::warn!("could not send a job status message: {e}");
                            None
                        }
                    }
                }
            },
            None => match api.send_message(*chat_id, &text, keyboard.as_ref()).await {
                Ok(new_id) => {
                    let _ = crate::staff::jobs::set_message_id(pool, *job_id, new_id).await;
                    Some(new_id)
                }
                Err(e) => {
                    log::warn!("could not send a job status message: {e}");
                    None
                }
            },
        };
        if let (Some(pump), Some(id)) = (&ctx.pump, id) {
            pump.seed(StatusKey::Job(*job_id), *chat_id, id, text);
        }
        return id.is_some();
    }
    if let Reply::CandidateJobStatus { chat_id, job_id, text } = reply {
        let message_id = api.send_message(*chat_id, text, None).await.ok();
        if let Err(error) = super::candidate_jobs::start(pool, *job_id, message_id).await {
            log::warn!("could not start candidate template job: {error}");
        }
        return message_id.is_some();
    }
    if let Reply::Ephemeral { chat_id, text, delete_after_secs } = reply {
        let text = render::fit_html(text, render::MAX_MESSAGE_CHARS);
        return match api.send_message(*chat_id, &text, None).await {
            Ok(id) => {
                let _ = crate::staff::ephemeral::record(pool, *chat_id, id, *delete_after_secs).await;
                true
            }
            Err(e) => {
                log::warn!("could not send an ephemeral staff message: {e}");
                false
            }
        };
    }
    if let Reply::SendPhotos { chat_id, profile_id: _, photo_ids } = reply {
        return match send_reply_photos(pool, api, &ctx.store, *chat_id, photo_ids).await {
            Ok(()) => true,
            Err(e) => {
                log::warn!("could not send profile photos: {e}");
                false
            }
        };
    }
    // A 429 must never stall the update loop. A cosmetic reply (a toast, a button clean-up, a delete) is simply
    // dropped; anything else retries once with a short wait, then a staff reply goes to the staff outbox with the
    // delay Telegram asked for and a candidate reply is logged.
    let cosmetic = matches!(reply, Reply::AnswerCallback { .. } | Reply::EditMarkup { .. } | Reply::Delete { .. });
    let mut result = perform_tracked(pool, api, reply).await;
    if let Err(TgError::RateLimited { retry_after_secs }) = result {
        touch(&ctx.status, |s| s.rate_limited += 1);
        if cosmetic {
            log::debug!("dropped a cosmetic reply that was rate limited");
            return false;
        }
        tokio::time::sleep(Duration::from_secs(retry_after_secs.min(5))).await;
        result = perform_tracked(pool, api, reply).await;
        if let Err(TgError::RateLimited { retry_after_secs }) = &result {
            touch(&ctx.status, |s| s.rate_limited += 1);
            if let (Some((update_id, index)), Reply::Send { chat_id, text, keyboard }) = (key, reply) {
                if let Err(error) = repo::enqueue_reply_retry(pool, ctx.bot, update_id, index, *chat_id, text, keyboard.as_ref()).await {
                    log::warn!("could not queue a rate-limited reply: {error}");
                }
                return false;
            }
            if ctx.bot == repo::Bot::Staff {
                if let Reply::Send { chat_id, text, keyboard } = reply {
                    if let Err(e) = repo::enqueue_staff_delayed(pool, *chat_id, "staff_reply", text, keyboard.as_ref(), *retry_after_secs).await {
                        log::warn!("could not queue a rate-limited staff reply: {e}");
                    }
                } else {
                    log::warn!("could not retry a rate-limited staff reply");
                }
            } else {
                log::warn!("dropped a candidate reply after repeated rate limits");
            }
            if !matches!(reply, Reply::RelayText { .. } | Reply::RelayMedia { .. }) {
                return false;
            }
        }
    }
    match result {
        Ok(()) => true,
        Err(e) => {
            if !cosmetic {
                if let (Some((update_id, index)), Reply::Send { chat_id, text, keyboard }) = (key, reply) {
                    if let Err(error) = repo::enqueue_reply_retry(pool, ctx.bot, update_id, index, *chat_id, text, keyboard.as_ref()).await {
                        log::warn!("could not queue a failed reply: {error}");
                    }
                }
            }
            match (&e, reply) {
                (TgError::Forbidden, Reply::Send { chat_id, .. } | Reply::RemoveKeyboard { chat_id, .. }) => {
                    // The person blocked the bot: no more messages to them, and one count for the operator alert.
                    let _ = repo::set_notifications_by_chat(pool, *chat_id, false).await;
                    touch(&ctx.status, |s| s.blocked_users += 1);
                }
                (_, Reply::Send { .. } | Reply::RemoveKeyboard { .. }) => log::warn!("could not send a reply: {e}"),
                (_, Reply::RelayText { sender, match_id, .. } | Reply::RelayMedia { sender, match_id, .. }) => {
                    log::warn!("could not relay a chat message: {e}");
                    let informed = repo::record_relay_failure(pool, sender, match_id, key).await;
                    if let Err(error) = &informed {
                        log::warn!("could not record a relay delivery failure: {error}");
                    }
                    let text = if informed.is_ok() {
                        sender.locale.pick("Not delivered. Your matchmaker has been told.", "پیام ارسال نشد. مشاورتان در جریان قرار گرفت.")
                    } else {
                        sender.locale.pick("Not delivered. Contact your matchmaker for help.", "پیام ارسال نشد. برای کمک با مشاورتان تماس بگیرید.")
                    };
                    let keyboard = vec![vec![super::types::button(sender.locale.pick("Open chats", "باز کردن گفتگوها"), "talk:list")]];
                    if api.send_message(sender.chat_id, text, Some(&keyboard)).await.is_err() {
                        if let Some((update_id, index)) = key {
                            let _ = repo::enqueue_reply_retry(pool, ctx.bot, update_id, index, sender.chat_id, text, Some(&keyboard)).await;
                        }
                    }
                }
                _ => {}
            }
            false
        }
    }
}

async fn perform_tracked(pool: &SqlitePool, api: &dyn TelegramApi, reply: &Reply) -> Result<(), TgError> {
    let (chat_id, match_id) = match reply {
        Reply::RelayText { chat_id, match_id, .. } | Reply::RelayMedia { chat_id, match_id, .. } => (chat_id, match_id),
        _ => return perform(api, reply).await,
    };
    let message_id = super::api::perform_relay(api, reply).await?;
    if message_id > 0 {
        if let Err(error) = sqlx::query("INSERT OR IGNORE INTO mm_match_chat_deliveries(chat_id,message_id,match_id) VALUES(?,?,?)")
            .bind(chat_id).bind(message_id).bind(match_id).execute(pool).await {
            log::warn!("could not record relayed message delivery: {error}");
        }
    }
    Ok(())
}

/// Send a preview's photos straight away (no outbox). Missing or failed photos are skipped.
async fn send_reply_photos(pool: &SqlitePool, api: &dyn TelegramApi, store: &PhotoStore, chat_id: i64, ids: &[String]) -> Result<(), TgError> {
    let mut photos = Vec::new();
    for id in ids {
        if let Some(photo) = PhotoRepo::get_by_id(pool, id).await.map_err(|e| TgError::Other(e.to_string()))? {
            if photo.status == "ready" {
                photos.push(photo);
            }
        }
    }
    send_photos(api, store, chat_id, &photos).await
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct RuntimeStatus {
    pub running: bool,
    pub bot_username: Option<String>,
    pub last_error: Option<String>,
    pub last_activity: Option<String>,
    pub processed_updates: u64,
    pub sent_messages: u64,
    pub blocked_users: u64,
    pub rate_limited: u64,
    pub conflicts: u64,
    /// The token was rejected: restarting cannot help.
    pub fatal_auth: bool,
    /// Identifies the run that wrote this status. Tasks carry the id they were started with so a task that
    /// outlives the 5 s join timeout cannot mark a newer run as stopped.
    #[serde(skip)]
    pub run: u64,
}

struct Running {
    cancel: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
}

const WORKER_STOPPED: &str = "The Telegram worker stopped unexpectedly. Press Start to restart it.";

/// Marks a run as over when its loop exits, however it exits. A panic inside an update handler unwinds through
/// the loop, so `Drop` runs and the status stops claiming the bot is alive. Cancelling the token also stops the
/// sibling loop, which would otherwise keep polling with a broken counterpart.
pub(super) struct RunGuard {
    status: Arc<Mutex<RuntimeStatus>>,
    run: u64,
    cancel: CancellationToken,
}

impl RunGuard {
    pub(super) fn new(status: Arc<Mutex<RuntimeStatus>>, run: u64, cancel: CancellationToken) -> Self {
        Self { status, run, cancel }
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
        // The token above may now have unblocked a newer start; only this run's own status is ours to touch.
        let Ok(mut s) = self.status.lock() else { return };
        if s.run != self.run {
            return;
        }
        s.running = false;
        if std::thread::panicking() && s.last_error.is_none() {
            s.last_error = Some(WORKER_STOPPED.into());
        }
    }
}

#[derive(Default)]
pub struct TelegramRuntime {
    running: tokio::sync::Mutex<Option<Running>>,
    status: Arc<Mutex<RuntimeStatus>>,
    state: SharedState,
    bot: repo::Bot,
    staff: Option<Arc<crate::staff::StaffRuntime>>,
    pump: Option<StatusPump>,
    jobs: Option<Arc<crate::staff::jobs::JobRunner>>,
}

/// Where the supervisor is in its life cycle. The desktop app never sets it and leaves it `Stopped`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SupState {
    #[default]
    Stopped,
    Starting,
    Running,
    Backoff,
    Fatal,
}

impl SupState {
    pub fn as_str(self) -> &'static str {
        match self {
            SupState::Stopped => "stopped",
            SupState::Starting => "starting",
            SupState::Running => "running",
            SupState::Backoff => "backoff",
            SupState::Fatal => "fatal",
        }
    }
}

pub type SharedState = Arc<Mutex<SupState>>;

impl TelegramRuntime {
    /// A runtime for the staff bot (the default is the candidate bot).
    pub fn for_bot(bot: repo::Bot) -> Self {
        Self { bot, ..Self::default() }
    }

    /// A staff runtime carrying the allowlist and reload handle.
    pub fn staff(staff: Arc<crate::staff::StaffRuntime>) -> Self {
        Self { bot: repo::Bot::Staff, staff: Some(staff), ..Self::default() }
    }

    /// Attach the bot's status pump so receipts and batch summaries are paced through it.
    pub fn with_pump(mut self, pump: StatusPump) -> Self {
        self.pump = Some(pump);
        self
    }

    /// Attach the staff bot's durable job runner so slow actions are handed to it.
    pub fn with_jobs(mut self, jobs: Arc<crate::staff::jobs::JobRunner>) -> Self {
        self.jobs = Some(jobs);
        self
    }

    pub fn bot(&self) -> repo::Bot {
        self.bot
    }

    pub fn status(&self) -> RuntimeStatus {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }

    pub fn sup_state(&self) -> SupState {
        self.state.lock().map(|s| *s).unwrap_or_default()
    }

    pub(super) fn set_sup_state(&self, next: SupState) {
        if let Ok(mut s) = self.state.lock() {
            *s = next;
        }
    }

    pub async fn start(&self, pool: SqlitePool, api: Arc<dyn TelegramApi>, photos_dir: PathBuf) -> Result<BotInfo, String> {
        self.start_with(pool, api, photos_dir, 0).await.map_err(|e| e.to_string())
    }

    /// `admin_chat_id` is the one chat that may use the operator commands; 0 turns them off.
    pub async fn start_with(&self, pool: SqlitePool, api: Arc<dyn TelegramApi>, photos_dir: PathBuf, admin_chat_id: i64) -> Result<BotInfo, TgError> {
        let bot = self.bot;
        let mut guard = self.running.lock().await;
        if let Some(running) = guard.as_ref() {
            // A revoked token ends the poll loop on its own, which leaves a dead handle behind while the
            // status already says "stopped". A task that died, by panic or otherwise, is just as dead. Reap
            // that handle so the operator can simply press Start again; a bot that is genuinely running is
            // still refused.
            let stopped = self.status.lock().map(|s| !s.running).unwrap_or(false);
            let dead = stopped || running.tasks.iter().any(|t| t.is_finished());
            if !dead {
                return Err(TgError::Other("The bot is already running".into()));
            }
            if let Some(r) = guard.take() {
                r.cancel.cancel();
                for t in r.tasks {
                    let _ = tokio::time::timeout(Duration::from_secs(5), t).await;
                }
            }
        }
        let me = api.get_me().await?;
        if bot == repo::Bot::Candidate {
            let _ = api.set_commands().await; // cosmetic; the staff bot pushes scoped menus instead
            if let Err(error) = clear_legacy_phone_keyboards(&pool, api.as_ref()).await {
                log::warn!("Could not clear legacy phone keyboards: {error}");
            }
        }
        repo::set_meta(&pool, username_meta_key(bot), &me.username).await.map_err(|e| TgError::Other(e.to_string()))?;
        let run = self.status.lock().map(|s| s.run).unwrap_or(0) + 1;
        if let Ok(mut s) = self.status.lock() {
            *s = RuntimeStatus { running: true, bot_username: Some(me.username.clone()), run, ..Default::default() };
        }
        let cancel = CancellationToken::new();
        let store = PhotoStore::new(photos_dir);
        let mut pump = self.pump.clone();
        if bot == repo::Bot::Candidate && pump.is_none() {
            let candidate_pump = super::status::StatusPump::spawn(pool.clone(), api.clone(), bot, cancel.clone());
            super::candidate_jobs::spawn(pool.clone(), api.clone(), candidate_pump.clone(), cancel.clone());
            pump = Some(candidate_pump);
        }
        let ctx = Ctx {
            status: self.status.clone(),
            admin_chat_id,
            state: self.state.clone(),
            store: store.clone(),
            bot,
            staff: self.staff.clone(),
            pump,
            jobs: self.jobs.clone(),
        };
        let poll = tokio::spawn(poll_loop(pool.clone(), api.clone(), store.clone(), cancel.clone(), ctx, run));
        let outbox = tokio::spawn(outbox_loop(pool, api, store, cancel.clone(), self.status.clone(), run, bot));
        *guard = Some(Running { cancel, tasks: vec![poll, outbox] });
        Ok(me)
    }

    pub async fn stop(&self) {
        let running = self.running.lock().await.take();
        if let Some(r) = running {
            r.cancel.cancel();
            for t in r.tasks {
                let _ = tokio::time::timeout(Duration::from_secs(5), t).await;
            }
        }
        if let Ok(mut s) = self.status.lock() {
            s.running = false;
        }
    }
}

fn touch(status: &Arc<Mutex<RuntimeStatus>>, f: impl FnOnce(&mut RuntimeStatus)) {
    if let Ok(mut s) = status.lock() {
        s.last_activity = Some(repo::now_str());
        f(&mut s);
    }
}

async fn sleep_or_cancel(cancel: &CancellationToken, d: Duration) -> bool {
    tokio::select! { _ = cancel.cancelled() => true, _ = tokio::time::sleep(d) => false }
}

/// How long polling pauses when Telegram reports another process polling with the same token (HTTP 409).
pub const CONFLICT_PAUSE: Duration = Duration::from_secs(30);

async fn poll_loop(pool: SqlitePool, api: Arc<dyn TelegramApi>, store: PhotoStore, cancel: CancellationToken, ctx: Ctx, run: u64) {
    let status = ctx.status.clone();
    let bot = ctx.bot;
    let _guard = RunGuard::new(status.clone(), run, cancel.clone());
    let mut offset = repo::last_update_id_bot(&pool, bot).await.unwrap_or(0) + 1;
    loop {
        let res = tokio::select! {
            _ = cancel.cancelled() => break,
            r = api.get_updates(offset, 25) => r,
        };
        match res {
            Ok(updates) => {
                touch(&status, |s| s.last_error = None);
                let mut ledger_failed = false;
                for u in updates {
                    let id = u.update_id;
                    if let Err(e) = process_update(&pool, api.as_ref(), u, &ctx).await {
                        log::error!("update ledger unavailable: {e}");
                        touch(&status, |s| s.last_error = Some("The update ledger is unavailable.".into()));
                        ledger_failed = true;
                        break;
                    }
                    offset = offset.max(id + 1);
                    let _ = repo::set_last_update_id_bot(&pool, bot, id).await;
                    touch(&status, |s| s.processed_updates += 1);
                }
                if ledger_failed {
                    if sleep_or_cancel(&cancel, Duration::from_secs(5)).await {
                        break;
                    }
                    continue;
                }
                // Only the candidate bot handles photos. After each batch (an empty one included, which is what a
                // quiet long poll returns) fetch the photos those updates queued, and any an earlier round could not.
                if bot == repo::Bot::Candidate {
                    if let Err(e) = download_pending_photos(&pool, api.as_ref(), &store).await {
                        log::warn!("photo download round failed: {e}");
                    }
                }
            }
            Err(TgError::Unauthorized) => {
                touch(&status, |s| {
                    s.last_error = Some("Telegram rejected the bot token. Check it in the Telegram settings.".into());
                    s.running = false;
                    s.fatal_auth = true;
                });
                // Nothing can work with a revoked token: stop the outbox loop too, and leave the handle
                // for start() to reap (see above).
                cancel.cancel();
                break;
            }
            Err(TgError::Conflict) => {
                touch(&status, |s| {
                    s.conflicts += 1;
                    s.last_error = Some("Another process is polling this bot; pausing before trying again.".into());
                });
                if sleep_or_cancel(&cancel, CONFLICT_PAUSE).await {
                    break;
                }
            }
            Err(TgError::RateLimited { retry_after_secs }) => {
                touch(&status, |s| s.rate_limited += 1);
                if sleep_or_cancel(&cancel, Duration::from_secs(retry_after_secs + 1)).await {
                    break;
                }
            }
            Err(e) => {
                touch(&status, |s| s.last_error = Some(e.to_string()));
                if sleep_or_cancel(&cancel, Duration::from_secs(5)).await {
                    break;
                }
            }
        }
    }
}

async fn outbox_loop(pool: SqlitePool, api: Arc<dyn TelegramApi>, store: PhotoStore, cancel: CancellationToken, status: Arc<Mutex<RuntimeStatus>>, run: u64, bot: repo::Bot) {
    let _guard = RunGuard::new(status.clone(), run, cancel.clone());
    let mut ticks: u64 = 0;
    loop {
        match flush_outbox_bot(&pool, bot, api.as_ref(), &store).await {
            Ok(st) => {
                if st.sent + st.blocked + st.rate_limited > 0 {
                    touch(&status, |s| {
                        s.sent_messages += st.sent as u64;
                        s.blocked_users += st.blocked as u64;
                        s.rate_limited += st.rate_limited as u64;
                    });
                }
            }
            Err(e) if e == TgError::Unauthorized.to_string() => {
                touch(&status, |s| {
                    s.last_error = Some("Telegram rejected the bot token. Check it in the Telegram settings.".into());
                    s.running = false;
                    s.fatal_auth = true;
                });
                break;
            }
            Err(e) => touch(&status, |s| s.last_error = Some(e)),
        }
        if bot == repo::Bot::Candidate {
            if let Err(error) = super::match_chat::expire(&pool).await {
                log::warn!("Could not expire introduction chats: {error}");
            }
        }
        // A farewell is the one message sent after a person's data is erased; it carries no profile data.
        if bot == repo::Bot::Candidate {
            if let Err(e) = send_farewells(&pool, api.as_ref()).await {
                log::warn!("farewell delivery failed: {e}");
            }
            if ticks % 5 == 0 {
                if let Err(e) = super::bottom_menu::cleanup_candidate(&pool, api.as_ref()).await {
                    log::debug!("Could not clear disconnected Telegram menus: {e}");
                }
            }
        }
        // Reminders and tidy-up are the candidate bot's job; running them on both bots would double-queue them.
        if bot == repo::Bot::Candidate && ticks % 300 == 0 {
            // every ~10 minutes (2s ticks): reminders; every ~hour: tidy old delivered messages
            if let Err(e) = notify::queue_reminders(&pool).await {
                log::warn!("reminders failed: {e}");
            }
            if let Err(e) = super::registration::queue_reminders(&pool).await {
                log::warn!("registration reminders failed: {e}");
            }
        }
        if bot == repo::Bot::Candidate && ticks % 1800 == 0 {
            let _ = repo::purge_outbox(&pool, 30).await;
            let _ = repo::purge_updates(&pool, 7).await;
        }
        ticks += 1;
        if sleep_or_cancel(&cancel, Duration::from_secs(2)).await {
            break;
        }
    }
}

#[cfg(test)]
mod phase0_tests {
    use super::*;
    use serde_json::json;

    fn update(value: serde_json::Value) -> Update {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn only_private_messages_from_people_count_as_person_updates() {
        let private = update(json!({"update_id": 1, "message": {"message_id": 1, "from": {"id": 5, "is_bot": false}, "chat": {"id": 5, "type": "private"}, "text": "hi"}}));
        assert!(is_person_update(&private));
        let group = update(json!({"update_id": 2, "message": {"message_id": 1, "from": {"id": 5, "is_bot": false}, "chat": {"id": -5, "type": "group"}, "text": "hi"}}));
        assert!(!is_person_update(&group));
        let bot = update(json!({"update_id": 3, "message": {"message_id": 1, "from": {"id": 5, "is_bot": true}, "chat": {"id": 5, "type": "private"}, "text": "hi"}}));
        assert!(!is_person_update(&bot));
        let callback = update(json!({"update_id": 4, "callback_query": {"id": "cb", "from": {"id": 5, "is_bot": false}, "data": "x"}}));
        assert!(is_person_update(&callback));
    }

    #[test]
    fn a_second_identical_press_within_ten_seconds_is_a_repeat() {
        let bot = repo::Bot::Staff;
        let chat = 900_001;
        assert!(!press_is_repeat(bot, chat, "phase0:probe"), "the first press is not a repeat");
        press_finished(bot, chat, "phase0:probe");
        assert!(press_is_repeat(bot, chat, "phase0:probe"), "the same button again is a repeat");
        assert!(!press_is_repeat(bot, chat, "phase0:other"), "a different button is not");
    }
}
