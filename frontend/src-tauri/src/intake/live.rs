//! The live sources: a message staff forward to the staff bot, and a post in an allowlisted channel.
//!
//! Each chat keeps a single `collecting` row. A new message is folded into it by the same rules the pure segmenter
//! uses (a text-bearing message starts a new person unless the open row has photos but no text; a photo joins while
//! it is inside the window and under ten photos). The 5-second ticker in the worker closes quiet rows.

use matchmaking_core::Locale;
use sqlx::SqlitePool;

use chrono::Utc;

use super::receipt;
use super::repo;
use super::segment::{source_key_for, ForwardOrigin, OriginKind, SegmentConfig, SourceKind, Unit, MAX_BUNDLE_PHOTOS, MAX_BUNDLE_TEXT_CHARS};
use crate::telegram::types::{Message, Reply};

fn text_of(msg: &Message) -> Option<String> {
    msg.text
        .as_ref()
        .or(msg.caption.as_ref())
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

/// The photo file ids one message carries: the largest size of a photo, or an image sent as a document.
fn photos_of(msg: &Message) -> Vec<String> {
    let mut photos = Vec::new();
    if let Some(sizes) = &msg.photo {
        if let Some(largest) = sizes.iter().max_by_key(|p| p.file_size.unwrap_or(p.width * p.height)) {
            photos.push(largest.file_id.clone());
        }
    }
    if let Some(doc) = &msg.document {
        if doc.mime_type.as_deref().map(|m| m.starts_with("image/")).unwrap_or(false) {
            photos.push(doc.file_id.clone());
        }
    }
    photos
}

fn unit_of(msg: &Message) -> Option<Unit> {
    let text = text_of(msg);
    let photos = photos_of(msg);
    if text.is_none() && photos.is_empty() {
        return None;
    }
    let origin = msg.forward_origin.as_ref().map(|o| ForwardOrigin {
        kind: match o.kind.as_str() {
            "channel" => OriginKind::Channel,
            "user" => OriginKind::User,
            _ => OriginKind::Hidden,
        },
        chat_id: o.chat.as_ref().map(|c| c.id),
        message_id: o.message_id,
        date: o.date,
    });
    Some(Unit { message_id: msg.message_id, date: msg.date, media_group_id: msg.media_group_id.clone(), text, photos, origin })
}

fn within(row: &repo::QueueRow, eff: i64, cfg: &SegmentConfig) -> bool {
    if eff < row.first_at {
        return false;
    }
    match cfg.source {
        SourceKind::Forward => eff - row.last_at <= cfg.bundle_quiet_secs,
        SourceKind::Channel | SourceKind::Export | SourceKind::Document => eff - row.first_at <= cfg.bundle_window_secs,
    }
}

fn cap_text(existing: &str, incoming: &str) -> String {
    if existing.trim().is_empty() {
        incoming.chars().take(MAX_BUNDLE_TEXT_CHARS).collect()
    } else {
        existing.to_string()
    }
}

struct Accumulated {
    row_id: i64,
    new: bool,
    closed: Option<repo::QueueRow>,
}

async fn accumulate(pool: &SqlitePool, cfg: &SegmentConfig, unit: &Unit, chat_id: i64) -> Result<Accumulated, String> {
    let eff = unit.origin.as_ref().and_then(|o| o.date).unwrap_or(unit.date);
    let has_text = unit.text.as_deref().map(|t| !t.trim().is_empty()).unwrap_or(false);
    let mut key = source_key_for(cfg, unit);
    if let Some(existing) = repo::find_by_source_key(pool, &key).await? {
        if cfg.source == SourceKind::Forward && key.starts_with("ch:")
            && (existing.chat_id != Some(chat_id) || existing.source_message_id != Some(unit.message_id)) {
            key = format!("fw:{chat_id}:{}", unit.message_id);
        } else {
            return Ok(Accumulated { row_id: existing.id, new: false, closed: None });
        }
    }
    if let Some(existing) = repo::find_by_source_key(pool, &key).await? {
        return Ok(Accumulated { row_id: existing.id, new: false, closed: None });
    }
    let open = repo::open_collecting(pool, cfg.source, chat_id).await?;

    let start_new = |closed: Option<repo::QueueRow>| {
        let cfg = cfg.clone();
        let unit = unit.clone();
        let key = key.clone();
        async move {
            let text = unit.text.clone().unwrap_or_default();
            let id = repo::insert_collecting(pool, cfg.source, &key, chat_id, &text, &unit.photos, eff).await?;
            Ok::<Accumulated, String>(Accumulated { row_id: id, new: true, closed })
        }
    };

    let Some(row) = open else {
        return start_new(None).await;
    };

    if has_text {
        if !row.text.trim().is_empty() {
            // A new person: close the open bundle and start another.
            repo::close_collecting(pool, row.id).await?;
            let closed = repo::get(pool, row.id).await?;
            return start_new(closed).await;
        }
        if within(&row, eff, cfg) {
            let text = cap_text(&row.text, unit.text.as_deref().unwrap_or(""));
            repo::append_collecting(pool, row.id, Some(&text), &[], eff).await?;
            return Ok(Accumulated { row_id: row.id, new: false, closed: None });
        }
        repo::close_collecting(pool, row.id).await?;
        let closed = repo::get(pool, row.id).await?;
        return start_new(closed).await;
    }

    // Photo-only.
    if within(&row, eff, cfg) && row.photos.len() < MAX_BUNDLE_PHOTOS {
        let room = MAX_BUNDLE_PHOTOS - row.photos.len();
        let photos: Vec<String> = unit.photos.iter().take(room).cloned().collect();
        repo::append_collecting(pool, row.id, None, &photos, eff).await?;
        return Ok(Accumulated { row_id: row.id, new: false, closed: None });
    }
    repo::close_collecting(pool, row.id).await?;
    let closed = repo::get(pool, row.id).await?;
    start_new(closed).await
}

/// Collect one message staff forwarded to the staff bot. Returns receipt replies to send or edit.
pub async fn collect_staff_message(pool: &SqlitePool, chat_id: i64, msg: &Message) -> Result<Vec<Reply>, String> {
    collect_staff_message_with(pool, chat_id, msg, None, None).await
}

/// Like [`collect_staff_message`], with the `[intake]` windows supplied by the caller.
pub async fn collect_staff_message_with(
    pool: &SqlitePool,
    chat_id: i64,
    msg: &Message,
    bundle_window_secs: Option<i64>,
    quiet_secs: Option<i64>,
) -> Result<Vec<Reply>, String> {
    let Some(unit) = unit_of(msg) else { return Ok(vec![]) };
    let mut cfg = SegmentConfig::new(SourceKind::Forward, chat_id);
    if let Some(window) = bundle_window_secs {
        cfg.bundle_window_secs = window;
    }
    if let Some(quiet) = quiet_secs {
        cfg.bundle_quiet_secs = quiet;
    }
    collect(pool, &cfg, chat_id, &unit).await
}

/// Enqueue typed text a staff member confirmed as a new profile with "Add as new profile". It builds the same
/// text-only unit `unit_of` would for the original message (no photos, no forward origin). It is idempotent by
/// source key, so tapping the button twice still queues exactly one bundle.
pub async fn collect_staff_text(
    pool: &SqlitePool,
    chat_id: i64,
    message_id: i64,
    text: &str,
    bundle_window_secs: Option<i64>,
    quiet_secs: Option<i64>,
) -> Result<Vec<Reply>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(vec![]);
    }
    let mut cfg = SegmentConfig::new(SourceKind::Forward, chat_id);
    if let Some(window) = bundle_window_secs {
        cfg.bundle_window_secs = window;
    }
    if let Some(quiet) = quiet_secs {
        cfg.bundle_quiet_secs = quiet;
    }
    let unit = Unit {
        message_id,
        date: Utc::now().timestamp(),
        media_group_id: None,
        text: Some(trimmed.to_string()),
        photos: Vec::new(),
        origin: None,
    };
    let key = source_key_for(&cfg, &unit);
    if let Some(existing) = repo::find_by_source_key(pool, &key).await? {
        let locale = crate::staff::state::locale(pool, chat_id).await.unwrap_or(Locale::Fa);
        return Ok(vec![receipt::reply(pool, &existing, chat_id, locale).await]);
    }
    collect(pool, &cfg, chat_id, &unit).await
}

/// Collect one post in an allowlisted channel.
pub async fn collect_channel_post(pool: &SqlitePool, channel_id: i64, msg: &Message) -> Result<Vec<Reply>, String> {
    collect_channel_post_with(pool, channel_id, msg, None).await
}

/// Like [`collect_channel_post`], with the `[intake]` bundle window supplied by the caller.
pub async fn collect_channel_post_with(pool: &SqlitePool, channel_id: i64, msg: &Message, bundle_window_secs: Option<i64>) -> Result<Vec<Reply>, String> {
    let Some(unit) = unit_of(msg) else { return Ok(vec![]) };
    let mut cfg = SegmentConfig::new(SourceKind::Channel, channel_id).with_channel(channel_id);
    if let Some(window) = bundle_window_secs {
        cfg.bundle_window_secs = window;
    }
    collect(pool, &cfg, channel_id, &unit).await
}

/// Handle a `channel_post` update: read it only when the channel is on the intake allowlist.
pub async fn handle_channel_post(
    pool: &SqlitePool,
    ctx: &crate::telegram::worker::Ctx,
    msg: &Message,
) -> Result<Vec<Reply>, String> {
    let Some(staff) = ctx.staff.as_ref() else { return Ok(vec![]) };
    if !staff.intake_enabled() {
        return Ok(vec![]);
    }
    if !staff.intake_channels().contains(&msg.chat.id) {
        return Ok(vec![]);
    }
    collect_channel_post_with(pool, msg.chat.id, msg, Some(staff.intake_bundle_window_secs())).await
}

async fn collect(pool: &SqlitePool, cfg: &SegmentConfig, chat_id: i64, unit: &Unit) -> Result<Vec<Reply>, String> {
    let outcome = accumulate(pool, cfg, unit, chat_id).await?;
    if outcome.new {
        sqlx::query("UPDATE mm_intake_queue SET source_message_id=? WHERE id=? AND source_message_id IS NULL")
            .bind(unit.message_id).bind(outcome.row_id).execute(pool).await.map_err(|error| error.to_string())?;
    }
    let locale = crate::staff::state::locale(pool, chat_id).await.unwrap_or(Locale::Fa);
    let mut replies = Vec::new();
    if let Some(closed) = outcome.closed {
        replies.push(receipt::reply(pool, &closed, chat_id, locale).await);
    }
    let row = repo::get(pool, outcome.row_id).await?.ok_or_else(|| "the collecting row vanished".to_string())?;
    replies.push(receipt::reply(pool, &row, chat_id, locale).await);
    Ok(replies)
}
