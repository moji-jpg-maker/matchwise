//! The durable intake queue and duplicate flags.
//!
//! One row is one bundle. `source_key` is unique, so the same post never enters twice (live, forwarded or
//! exported). `text_hash` is the normalized text, so the same person pasted twice is marked `duplicate`. The live
//! collectors keep a single `collecting` row per chat and the 5-second ticker closes quiet ones; the export importer
//! writes `queued` rows directly.

use chrono::Utc;
use matchmaking_core::Value;
use serde::Serialize;
use sqlx::{Row, SqlitePool};

use super::segment::{normalize_text, sha256_hex, Bundle, SourceKind};
use crate::mm::repository::{MmRepository, ORG};

fn now() -> String {
    Utc::now().to_rfc3339()
}

fn bad(msg: impl Into<String>) -> sqlx::Error {
    sqlx::Error::Protocol(msg.into())
}

/// One queue row.
#[derive(Debug, Clone)]
pub struct QueueRow {
    pub id: i64,
    pub source_kind: String,
    pub source_key: String,
    pub chat_id: Option<i64>,
    pub text: String,
    pub text_hash: Option<String>,
    pub photos: Vec<String>,
    pub status: String,
    pub profile_id: Option<String>,
    pub attempts: i64,
    pub next_attempt_at: i64,
    pub receipt_dirty: bool,
    pub receipt_revision: i64,
    pub source_message_id: Option<i64>,
    pub error: Option<String>,
    pub first_at: i64,
    pub last_at: i64,
    pub receipt_message_id: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

const COLS: &str = "id, source_kind, source_key, chat_id, text, text_hash, photos, status, profile_id, attempts, next_attempt_at, receipt_dirty, receipt_revision, source_message_id, error, first_at, last_at, receipt_message_id, created_at, updated_at";

fn row_to_queue(row: &sqlx::sqlite::SqliteRow) -> Result<QueueRow, sqlx::Error> {
    let photos: String = row.get("photos");
    Ok(QueueRow {
        id: row.get("id"),
        source_kind: row.get("source_kind"),
        source_key: row.get("source_key"),
        chat_id: row.get("chat_id"),
        text: row.get("text"),
        text_hash: row.get("text_hash"),
        photos: serde_json::from_str(&photos).unwrap_or_default(),
        status: row.get("status"),
        profile_id: row.get("profile_id"),
        attempts: row.get("attempts"),
        next_attempt_at: row.get("next_attempt_at"),
        receipt_dirty: row.get::<i64, _>("receipt_dirty") != 0,
        receipt_revision: row.get("receipt_revision"),
        source_message_id: row.get("source_message_id"),
        error: row.get("error"),
        first_at: row.get("first_at"),
        last_at: row.get("last_at"),
        receipt_message_id: row.get("receipt_message_id"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

/// The result of trying to enqueue one bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InsertOutcome {
    pub inserted: bool,
    pub duplicate: bool,
    pub orphan: bool,
    pub id: Option<i64>,
}

/// Counts by status, for `/intake`, the digest and the admin API.
#[derive(Debug, Clone, Default, Serialize)]
pub struct IntakeCounts {
    pub collecting: i64,
    pub queued: i64,
    pub processing: i64,
    pub done: i64,
    pub failed: i64,
    pub cancelled: i64,
    pub orphan: i64,
    pub duplicate: i64,
}

impl IntakeCounts {
    pub fn total_open(&self) -> i64 {
        self.collecting + self.queued + self.processing
    }

    /// Every row in the set, whatever its state. Used to draw the batch progress bar.
    pub fn total(&self) -> i64 {
        self.collecting + self.queued + self.processing + self.done + self.failed + self.cancelled + self.orphan + self.duplicate
    }

    /// Rows that have reached a terminal state.
    pub fn settled(&self) -> i64 {
        self.done + self.failed + self.cancelled + self.orphan + self.duplicate
    }
}

/// Whether a normalized text hash is already queued or done.
pub async fn text_hash_seen(pool: &SqlitePool, hash: &str) -> Result<bool, String> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM mm_intake_queue WHERE org_id=? AND text_hash=? AND status IN ('collecting','queued','processing','done')",
    )
    .bind(ORG)
    .bind(hash)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(count > 0)
}

async fn source_key_seen(pool: &SqlitePool, key: &str) -> Result<bool, String> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_intake_queue WHERE org_id=? AND source_key=?")
        .bind(ORG)
        .bind(key)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(count > 0)
}

/// Insert a finished bundle as `queued` (or `orphan`). A repeated source key or normalized text is a duplicate and
/// is not inserted.
pub async fn insert_bundle(pool: &SqlitePool, bundle: &Bundle, chat_id: Option<i64>) -> Result<InsertOutcome, String> {
    if source_key_seen(pool, &bundle.source_key).await? {
        return Ok(InsertOutcome { inserted: false, duplicate: true, orphan: bundle.orphan, id: None });
    }
    let hash = bundle.text_hash();
    if let Some(hash) = &hash {
        if text_hash_seen(pool, hash).await? {
            return Ok(InsertOutcome { inserted: false, duplicate: true, orphan: bundle.orphan, id: None });
        }
    }
    let status = if bundle.orphan { "orphan" } else { "queued" };
    let photos = serde_json::to_string(&bundle.photos).map_err(|e| e.to_string())?;
    let result = sqlx::query(
        "INSERT INTO mm_intake_queue
            (org_id, source_kind, source_key, chat_id, text, text_hash, photos, status, first_at, last_at, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(ORG)
    .bind(bundle.source_kind.as_str())
    .bind(&bundle.source_key)
    .bind(chat_id)
    .bind(&bundle.text)
    .bind(&hash)
    .bind(&photos)
    .bind(status)
    .bind(bundle.first_at)
    .bind(bundle.last_at)
    .bind(now())
    .bind(now())
    .execute(pool)
    .await;
    match result {
        Ok(done) => Ok(InsertOutcome { inserted: true, duplicate: false, orphan: bundle.orphan, id: Some(done.last_insert_rowid()) }),
        Err(e) if e.as_database_error().is_some_and(|d| d.is_unique_violation()) => {
            Ok(InsertOutcome { inserted: false, duplicate: true, orphan: bundle.orphan, id: None })
        }
        Err(e) => Err(e.to_string()),
    }
}

/// The open collecting row for a chat, if any.
pub async fn open_collecting(pool: &SqlitePool, source_kind: SourceKind, chat_id: i64) -> Result<Option<QueueRow>, String> {
    let row = sqlx::query(&format!(
        "SELECT {COLS} FROM mm_intake_queue WHERE org_id=? AND source_kind=? AND chat_id=? AND status='collecting' ORDER BY id DESC LIMIT 1"
    ))
    .bind(ORG)
    .bind(source_kind.as_str())
    .bind(chat_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    row.as_ref().map(row_to_queue).transpose().map_err(|e| e.to_string())
}

/// A queue row with this source key, whatever its status. Keeps a repeated "Add as new profile" idempotent.
pub async fn find_by_source_key(pool: &SqlitePool, key: &str) -> Result<Option<QueueRow>, String> {
    let row = sqlx::query(&format!("SELECT {COLS} FROM mm_intake_queue WHERE org_id=? AND source_key=?"))
        .bind(ORG)
        .bind(key)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
    row.as_ref().map(row_to_queue).transpose().map_err(|e| e.to_string())
}

/// Start a new collecting row. Returns its id.
pub async fn insert_collecting(
    pool: &SqlitePool,
    source_kind: SourceKind,
    source_key: &str,
    chat_id: i64,
    text: &str,
    photos: &[String],
    first_at: i64,
) -> Result<i64, String> {
    let photos = serde_json::to_string(photos).map_err(|e| e.to_string())?;
    let result = sqlx::query(
        "INSERT INTO mm_intake_queue
            (org_id, source_kind, source_key, chat_id, text, photos, status, first_at, last_at, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, 'collecting', ?, ?, ?, ?)",
    )
    .bind(ORG)
    .bind(source_kind.as_str())
    .bind(source_key)
    .bind(chat_id)
    .bind(text)
    .bind(&photos)
    .bind(first_at)
    .bind(first_at)
    .bind(now())
    .bind(now())
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(result.last_insert_rowid())
}

/// Append a text and/or photos to an open collecting row.
pub async fn append_collecting(pool: &SqlitePool, id: i64, text: Option<&str>, photos: &[String], last_at: i64) -> Result<(), String> {
    if let Some(text) = text {
        sqlx::query("UPDATE mm_intake_queue SET text = ?, last_at = ?, updated_at = ? WHERE id = ?")
            .bind(text)
            .bind(last_at)
            .bind(now())
            .bind(id)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
    }
    if !photos.is_empty() {
        let row = get(pool, id).await?.ok_or_else(|| "the collecting row vanished".to_string())?;
        let mut all = row.photos;
        all.extend(photos.iter().cloned());
        let json = serde_json::to_string(&all).map_err(|e| e.to_string())?;
        sqlx::query("UPDATE mm_intake_queue SET photos = ?, last_at = ?, updated_at = ? WHERE id = ?")
            .bind(json)
            .bind(last_at)
            .bind(now())
            .bind(id)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Close a collecting row: `queued` when it has text, otherwise `orphan`. Computes the text hash.
pub async fn close_collecting(pool: &SqlitePool, id: i64) -> Result<(), String> {
    let Some(row) = get(pool, id).await? else { return Ok(()) };
    let normalized = normalize_text(&row.text);
    if normalized.is_empty() {
        sqlx::query("UPDATE mm_intake_queue SET status='orphan', updated_at=? WHERE id=? AND status='collecting' AND receipt_revision=?")
            .bind(now())
            .bind(id)
            .bind(row.receipt_revision)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    let hash = sha256_hex(normalized.as_bytes());
    // A text already queued or done is a duplicate; keep the row but mark it so it is visible and skipped.
    let duplicate = text_hash_seen_excluding(pool, &hash, id).await?;
    let status = if duplicate { "duplicate" } else { "queued" };
    sqlx::query("UPDATE mm_intake_queue SET status=?, text_hash=?, updated_at=? WHERE id=? AND status='collecting' AND receipt_revision=?")
        .bind(status)
        .bind(&hash)
        .bind(now())
        .bind(id)
        .bind(row.receipt_revision)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

async fn text_hash_seen_excluding(pool: &SqlitePool, hash: &str, id: i64) -> Result<bool, String> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM mm_intake_queue WHERE org_id=? AND text_hash=? AND id<>? AND status IN ('collecting','queued','processing','done')",
    )
    .bind(ORG)
    .bind(hash)
    .bind(id)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(count > 0)
}

/// Close every collecting row whose last unit is older than `quiet_secs`. Returns the ids closed.
pub async fn close_quiet(pool: &SqlitePool, quiet_secs: i64, now_ts: i64) -> Result<Vec<i64>, String> {
    let cutoff = now_ts - quiet_secs;
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM mm_intake_queue WHERE org_id=? AND status='collecting' AND last_at<=? ORDER BY id",
    )
    .bind(ORG)
    .bind(cutoff)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    for id in &ids {
        close_collecting(pool, *id).await?;
    }
    Ok(ids)
}

pub async fn get(pool: &SqlitePool, id: i64) -> Result<Option<QueueRow>, String> {
    let row = sqlx::query(&format!("SELECT {COLS} FROM mm_intake_queue WHERE id=? AND org_id=?"))
        .bind(id)
        .bind(ORG)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
    row.as_ref().map(row_to_queue).transpose().map_err(|e| e.to_string())
}

/// Claim the oldest queued row for processing, bumping its attempt count.
pub async fn claim_next(pool: &SqlitePool) -> Result<Option<QueueRow>, String> {
    let row = sqlx::query(&format!(
        "UPDATE mm_intake_queue SET status='processing', attempts=attempts+1, updated_at=?
         WHERE id = (SELECT id FROM mm_intake_queue WHERE org_id=? AND status='queued' AND next_attempt_at<=? ORDER BY first_at, id LIMIT 1)
         RETURNING {COLS}"
    ))
    .bind(now())
    .bind(ORG)
    .bind(Utc::now().timestamp())
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    row.as_ref().map(row_to_queue).transpose().map_err(|e| e.to_string())
}

pub async fn mark_done(pool: &SqlitePool, id: i64, profile_id: &str) -> Result<bool, String> {
    let result = sqlx::query("UPDATE mm_intake_queue SET status='done', profile_id=?, error=NULL, updated_at=? WHERE id=? AND status='processing'")
        .bind(profile_id)
        .bind(now())
        .bind(id)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(result.rows_affected() != 0)
}

/// Remember the profile a row created, so a restart mid-processing resumes instead of creating a second one.
pub async fn set_profile(pool: &SqlitePool, id: i64, profile_id: &str) -> Result<bool, String> {
    let result = sqlx::query("UPDATE mm_intake_queue SET profile_id=?, updated_at=? WHERE id=? AND status='processing'")
        .bind(profile_id)
        .bind(now())
        .bind(id)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(result.rows_affected() != 0)
}

pub async fn mark_failed(pool: &SqlitePool, id: i64, error: &str) -> Result<bool, String> {
    let result = sqlx::query("UPDATE mm_intake_queue SET status='failed', error=?, updated_at=? WHERE id=? AND status='processing'")
        .bind(error)
        .bind(now())
        .bind(id)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(result.rows_affected() != 0)
}

/// Put a row back in the queue after a transient failure, keeping its attempt count.
pub async fn requeue(pool: &SqlitePool, id: i64, error: &str) -> Result<bool, String> {
    let attempts: i64 = sqlx::query_scalar("SELECT attempts FROM mm_intake_queue WHERE id=? AND status='processing'")
        .bind(id)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    let backoff = backoff_secs(attempts);
    let next = Utc::now().timestamp() + backoff;
    let result = sqlx::query("UPDATE mm_intake_queue SET status='queued', error=?, next_attempt_at=?, updated_at=? WHERE id=?")
        .bind(error)
        .bind(next)
        .bind(now())
        .bind(id)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(result.rows_affected() != 0)
}

/// Exponential backoff between attempts: 30s, 60s, 120s, capped at ten minutes.
pub fn backoff_secs(attempts: i64) -> i64 {
    let shift = attempts.clamp(1, 6) as u32 - 1;
    (30i64 << shift).min(600)
}

/// Reset rows left `processing` by a crash so they resume.
pub async fn reset_processing(pool: &SqlitePool) -> Result<u64, String> {
    let done = sqlx::query("UPDATE mm_intake_queue SET status='queued', error='restart_resume', next_attempt_at=0, updated_at=? WHERE org_id=? AND status='processing'")
        .bind(now())
        .bind(ORG)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(done.rows_affected())
}

/// Retry one failed row from its receipt.
pub async fn retry_row(pool: &SqlitePool, chat_id: i64, id: i64) -> Result<Option<QueueRow>, String> {
    let row = sqlx::query(&format!(
        "UPDATE mm_intake_queue SET status='queued', error=NULL, attempts=0, next_attempt_at=0, updated_at=?
         WHERE org_id=? AND id=? AND chat_id=? AND status='failed' RETURNING {COLS}"
    )).bind(now()).bind(ORG).bind(id).bind(chat_id).fetch_optional(pool).await.map_err(|error| error.to_string())?;
    row.as_ref().map(row_to_queue).transpose().map_err(|error| error.to_string())
}

/// Put every failed row back in the queue (the `/intake` Retry button).
pub async fn retry_failed(pool: &SqlitePool) -> Result<u64, String> {
    let done = sqlx::query("UPDATE mm_intake_queue SET status='queued', error=NULL, attempts=0, next_attempt_at=0, updated_at=? WHERE org_id=? AND status='failed'")
        .bind(now())
        .bind(ORG)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(done.rows_affected())
}

/// Mark every still-queued row of one document batch `cancelled`. A row already being processed finishes normally.
pub async fn cancel_remaining(pool: &SqlitePool, prefix: &str) -> Result<u64, String> {
    let len = prefix.chars().count() as i64;
    let done = sqlx::query(
        "UPDATE mm_intake_queue SET status='cancelled', updated_at=?
         WHERE org_id=? AND status='queued' AND substr(source_key, 1, ?) = ?",
    )
    .bind(now())
    .bind(ORG)
    .bind(len)
    .bind(prefix)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(done.rows_affected())
}

/// Put a batch's cancelled rows back in the queue (the Resume button).
pub async fn resume_cancelled(pool: &SqlitePool, prefix: &str) -> Result<u64, String> {
    let len = prefix.chars().count() as i64;
    let done = sqlx::query(
        "UPDATE mm_intake_queue SET status='queued', updated_at=?
         WHERE org_id=? AND status='cancelled' AND error IS NOT 'profile_deleted' AND substr(source_key, 1, ?) = ?",
    )
    .bind(now())
    .bind(ORG)
    .bind(len)
    .bind(prefix)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(done.rows_affected())
}

/// Put one batch's failed rows back in the queue with a fresh attempt count.
pub async fn retry_failed_batch(pool: &SqlitePool, prefix: &str) -> Result<u64, String> {
    let len = prefix.chars().count() as i64;
    let done = sqlx::query(
        "UPDATE mm_intake_queue SET status='queued', error=NULL, attempts=0, next_attempt_at=0, updated_at=?
         WHERE org_id=? AND status='failed' AND substr(source_key, 1, ?) = ?",
    )
    .bind(now())
    .bind(ORG)
    .bind(len)
    .bind(prefix)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(done.rows_affected())
}

/// Rows that still have a receipt message and are not finished, so a held state can be shown on them.
pub async fn open_receipts(pool: &SqlitePool) -> Result<Vec<QueueRow>, String> {
    let rows = sqlx::query(&format!(
        "SELECT {COLS} FROM mm_intake_queue
         WHERE org_id=? AND chat_id IS NOT NULL AND (source_kind != 'document' OR receipt_message_id IS NOT NULL) AND (receipt_dirty=1 OR (receipt_message_id IS NOT NULL AND status IN ('collecting','queued','processing')))
         ORDER BY id"
    ))
    .bind(ORG)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    rows.iter().map(row_to_queue).collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

pub async fn set_receipt(pool: &SqlitePool, id: i64, message_id: i64) -> Result<(), String> {
    sqlx::query("UPDATE mm_intake_queue SET receipt_message_id=?, updated_at=? WHERE id=?")
        .bind(message_id)
        .bind(now())
        .bind(id)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Point every row whose `source_key` starts with `key_prefix` at one shared receipt message.
pub async fn set_receipt_for_prefix(pool: &SqlitePool, key_prefix: &str, message_id: i64) -> Result<(), String> {
    let len = key_prefix.chars().count() as i64;
    sqlx::query("UPDATE mm_intake_queue SET receipt_message_id=?, updated_at=? WHERE org_id=? AND substr(source_key, 1, ?) = ?")
        .bind(message_id)
        .bind(now())
        .bind(ORG)
        .bind(len)
        .bind(key_prefix)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Counts by status for the rows that share a source-key prefix. Uses `substr` rather than `LIKE`, because a file id
/// may contain `_`, which `LIKE` treats as a wildcard.
pub async fn batch_counts(pool: &SqlitePool, key_prefix: &str) -> Result<IntakeCounts, String> {
    let len = key_prefix.chars().count() as i64;
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT status, COUNT(*) FROM mm_intake_queue WHERE org_id=? AND substr(source_key, 1, ?) = ? GROUP BY status",
    )
    .bind(ORG)
    .bind(len)
    .bind(key_prefix)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let mut counts = IntakeCounts::default();
    for (status, n) in rows {
        match status.as_str() {
            "collecting" => counts.collecting = n,
            "queued" => counts.queued = n,
            "processing" => counts.processing = n,
            "done" => counts.done = n,
            "failed" => counts.failed = n,
            "cancelled" => counts.cancelled = n,
            "orphan" => counts.orphan = n,
            "duplicate" => counts.duplicate = n,
            _ => {}
        }
    }
    Ok(counts)
}

/// Where this row sits among the queued rows, in the order the worker claims them (1 = next). A row that is not
/// queued reports the position it would take.
pub async fn queue_position(pool: &SqlitePool, row: &QueueRow) -> Result<i64, String> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM mm_intake_queue
         WHERE org_id=? AND status='queued' AND (first_at < ? OR (first_at = ? AND id <= ?))",
    )
    .bind(ORG)
    .bind(row.first_at)
    .bind(row.first_at)
    .bind(row.id)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())
}

/// Counts by status.
pub async fn counts(pool: &SqlitePool) -> Result<IntakeCounts, String> {
    let rows: Vec<(String, i64)> = sqlx::query_as("SELECT status, COUNT(*) FROM mm_intake_queue WHERE org_id=? GROUP BY status")
        .bind(ORG)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
    let mut counts = IntakeCounts::default();
    for (status, n) in rows {
        match status.as_str() {
            "collecting" => counts.collecting = n,
            "queued" => counts.queued = n,
            "processing" => counts.processing = n,
            "done" => counts.done = n,
            "failed" => counts.failed = n,
            "cancelled" => counts.cancelled = n,
            "orphan" => counts.orphan = n,
            "duplicate" => counts.duplicate = n,
            _ => {}
        }
    }
    Ok(counts)
}

/// The number of intake extraction runs today, for the separate `[intake]` model-call budget.
pub async fn calls_today(pool: &SqlitePool) -> Result<i64, String> {
    let today = Utc::now().format("%Y-%m-%d").to_string();
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM mm_ai_runs r
         JOIN mm_intake_notes n ON n.profile_id = r.profile_id
         WHERE n.org_id=? AND n.batch_id LIKE 'intake:%' AND substr(r.created_at,1,10)=?",
    )
    .bind(ORG)
    .bind(today)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(count)
}

// ------------------------------------------------------------------ duplicate flags

/// One open duplicate flag, with the other profile's id.
#[derive(Debug, Clone, Serialize)]
pub struct DuplicateFlag {
    pub id: i64,
    pub profile_id: String,
    pub other_profile_id: String,
    pub reason: String,
    pub created_at: String,
}

pub async fn insert_flag(pool: &SqlitePool, profile_id: &str, other_profile_id: &str, reason: &str) -> Result<(), String> {
    if profile_id == other_profile_id {
        return Ok(());
    }
    let exists: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM mm_duplicate_flags WHERE org_id=? AND resolved_at IS NULL AND reason=? AND ((profile_id=? AND other_profile_id=?) OR (profile_id=? AND other_profile_id=?))",
    )
    .bind(ORG)
    .bind(reason)
    .bind(profile_id)
    .bind(other_profile_id)
    .bind(other_profile_id)
    .bind(profile_id)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    if exists > 0 {
        return Ok(());
    }
    let id = sqlx::query("INSERT INTO mm_duplicate_flags (org_id, profile_id, other_profile_id, reason, created_at) VALUES (?, ?, ?, ?, ?)")
        .bind(ORG)
        .bind(profile_id)
        .bind(other_profile_id)
        .bind(reason)
        .bind(now())
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?
        .last_insert_rowid();
    crate::mm::inbox::record(pool, "duplicate", profile_id, Some(&id.to_string()))
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Open duplicate flags, newest first.
pub async fn open_flags(pool: &SqlitePool) -> Result<Vec<DuplicateFlag>, String> {
    let rows = sqlx::query("SELECT id, profile_id, other_profile_id, reason, created_at FROM mm_duplicate_flags WHERE org_id=? AND resolved_at IS NULL ORDER BY id DESC")
        .bind(ORG)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
    rows.iter()
        .map(|row| {
            Ok(DuplicateFlag {
                id: row.get("id"),
                profile_id: row.get("profile_id"),
                other_profile_id: row.get("other_profile_id"),
                reason: row.get("reason"),
                created_at: row.get("created_at"),
            })
        })
        .collect()
}

pub async fn flags_for_profile(pool: &SqlitePool, profile_id: &str) -> Result<Vec<DuplicateFlag>, String> {
    let rows = sqlx::query("SELECT id, profile_id, other_profile_id, reason, created_at FROM mm_duplicate_flags WHERE org_id=? AND resolved_at IS NULL AND (profile_id=? OR other_profile_id=?) ORDER BY id DESC")
        .bind(ORG)
        .bind(profile_id)
        .bind(profile_id)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
    rows.iter()
        .map(|row| {
            Ok(DuplicateFlag {
                id: row.get("id"),
                profile_id: row.get("profile_id"),
                other_profile_id: row.get("other_profile_id"),
                reason: row.get("reason"),
                created_at: row.get("created_at"),
            })
        })
        .collect()
}

pub async fn resolve_flag(pool: &SqlitePool, id: i64) -> Result<(), String> {
    sqlx::query("UPDATE mm_duplicate_flags SET resolved_at=? WHERE id=? AND org_id=?")
        .bind(now())
        .bind(id)
        .bind(ORG)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn get_flag(pool: &SqlitePool, id: i64) -> Result<Option<DuplicateFlag>, String> {
    let row = sqlx::query("SELECT id, profile_id, other_profile_id, reason, created_at FROM mm_duplicate_flags WHERE id=? AND org_id=?")
        .bind(id)
        .bind(ORG)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
    row.as_ref()
        .map(|row| {
            Ok(DuplicateFlag {
                id: row.get("id"),
                profile_id: row.get("profile_id"),
                other_profile_id: row.get("other_profile_id"),
                reason: row.get("reason"),
                created_at: row.get("created_at"),
            })
        })
        .transpose()
}

/// The source a profile arrived from (forward, channel or export), for the card's source line.
pub async fn source_kind_for_profile(pool: &SqlitePool, profile_id: &str) -> Result<Option<String>, String> {
    sqlx::query_scalar("SELECT source_kind FROM mm_intake_queue WHERE profile_id=? AND org_id=? ORDER BY id LIMIT 1")
        .bind(profile_id)
        .bind(ORG)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())
}

/// Normalize a phone number to its last ten digits, so `+98 912 345 6789` and `09123456789` compare equal.
pub fn normalize_phone(raw: &str) -> Option<String> {
    let mut digits = String::new();
    for ch in raw.chars() {
        let d = match ch {
            '0'..='9' => ch,
            '\u{06F0}'..='\u{06F9}' => char::from(b'0' + (ch as u32 - 0x06F0) as u8),
            '\u{0660}'..='\u{0669}' => char::from(b'0' + (ch as u32 - 0x0660) as u8),
            _ => continue,
        };
        digits.push(d);
    }
    if digits.len() < 10 {
        return None;
    }
    Some(digits[digits.len() - 10..].to_string())
}

/// Find another active profile whose phone normalizes to the same ten digits.
pub async fn phone_match(pool: &SqlitePool, profile_id: &str, phone: &str) -> Result<Option<String>, String> {
    let Some(target) = normalize_phone(phone) else { return Ok(None) };
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT id, data FROM mm_profiles WHERE org_id=? AND status='active' AND id<>?")
        .bind(ORG)
        .bind(profile_id)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
    for (id, data) in rows {
        let Ok(fields) = serde_json::from_str::<serde_json::Value>(&data) else { continue };
        if let Some(value) = fields.get("phone").and_then(|e| e.get("value")) {
            if let Some(text) = value.as_str() {
                if normalize_phone(text).as_deref() == Some(target.as_str()) {
                    return Ok(Some(id));
                }
            }
        }
    }
    Ok(None)
}

/// Raise a `phone` duplicate flag when this profile's phone number already belongs to another active profile.
/// Returns whether a flag was raised. The profiles stay active; the operator resolves the pair from the Inbox.
pub async fn flag_phone_duplicate(pool: &SqlitePool, profile_id: &str) -> Result<bool, String> {
    let Some(stored) = MmRepository::get_profile(pool, profile_id).await.map_err(|e| e.to_string())? else {
        return Ok(false);
    };
    let Some(Value::Text(phone)) = stored.profile.get("phone") else { return Ok(false) };
    match phone_match(pool, profile_id, phone).await? {
        Some(other) => {
            insert_flag(pool, profile_id, &other, "phone").await?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// The `bad` helper is kept for callers that want a typed error.
pub async fn flag_registration_duplicates(pool: &SqlitePool, profile_id: &str) -> Result<(), String> {
    flag_phone_duplicate(pool, profile_id).await?;
    let Some(stored) = MmRepository::get_profile(pool, profile_id).await.map_err(|error| error.to_string())? else {
        return Ok(());
    };
    let name_date = |profile: &matchmaking_core::Profile| match (profile.get("full_name"), profile.get("date_of_birth")) {
        (Some(Value::Text(name)), Some(Value::Text(date))) if !name.trim().is_empty() && !date.trim().is_empty() =>
            Some((crate::telegram::registration::ownership_text(name), crate::telegram::registration::ownership_text(date))),
        _ => None,
    };
    let expected = name_date(&stored.profile);
    let related: Vec<String> = sqlx::query_scalar("SELECT DISTINCT other.profile_id FROM mm_telegram_identities own
        JOIN mm_telegram_identities other USING (telegram_user_id) WHERE own.profile_id = ? AND other.profile_id != ?")
        .bind(profile_id).bind(profile_id).fetch_all(pool).await.map_err(|error| error.to_string())?;
    for other in MmRepository::list_profiles(pool, false).await.map_err(|error| error.to_string())? {
        if other.status != "active" || other.profile.id == profile_id { continue; }
        if related.contains(&other.profile.id) {
            insert_flag(pool, profile_id, &other.profile.id, "telegram_user_id").await?;
        } else if expected.is_some() && expected == name_date(&other.profile) {
            insert_flag(pool, profile_id, &other.profile.id, "name_birth_date").await?;
        }
    }
    Ok(())
}

#[allow(dead_code)]
pub(crate) fn protocol_error(msg: impl Into<String>) -> sqlx::Error {
    bad(msg)
}
