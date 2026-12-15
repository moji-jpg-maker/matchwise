//! Document intake from the staff bot: a `.txt` or `.json` file becomes a batch of queue rows and one summary
//! message. The file is checked for kind, size and UTF-8 before anything is written; a refusal leaves the queue
//! untouched. The audit records the file's stable id, never its contents.

use matchmaking_core::Locale;
use matchmaking_core::autonomy::Actor;
use sqlx::SqlitePool;

use super::render::{failure, Failure};
use crate::intake::document::{self, DocError, MAX_DOCUMENT_BYTES};
use crate::intake::receipt::{self, BatchHandles, BatchView};
use crate::intake::repo::{self as intake_repo, IntakeCounts};
use crate::mm::repository::MmRepository;
use crate::telegram::types::{Message, Reply};
use crate::telegram::worker::Ctx;

fn not_a_file(locale: Locale) -> String {
    locale.pick("Send a .txt or .json file, or /cancel.", "یک فایل .txt یا .json بفرستید یا /cancel را بزنید.").to_string()
}

fn only_txt_json(locale: Locale) -> String {
    locale.pick("Only .txt or .json files.", "فقط فایل‌های .txt یا .json.").to_string()
}

fn too_large(locale: Locale) -> String {
    locale.pick("The file is larger than 2 MB.", "حجم فایل بیشتر از ۲ مگابایت است.").to_string()
}

fn not_utf8(locale: Locale) -> String {
    locale.pick("The file is not UTF-8 text.", "فایل متن UTF-8 نیست.").to_string()
}

/// Handle one document sent for batch intake. Returns the one summary reply, or a plain refusal.
pub(crate) async fn handle(pool: &SqlitePool, ctx: &Ctx, chat_id: i64, loc: Locale, msg: &Message) -> Vec<Reply> {
    let Some(doc) = msg.document.as_ref() else {
        return vec![Reply::text(chat_id, not_a_file(loc))];
    };
    let Some(kind) = document::classify(doc.file_name.as_deref(), doc.mime_type.as_deref()) else {
        return vec![Reply::text(chat_id, only_txt_json(loc))];
    };
    if doc.file_size.is_some_and(|n| n > MAX_DOCUMENT_BYTES as i64) {
        return vec![Reply::text(chat_id, too_large(loc))];
    }
    if let Some(jobs) = &ctx.jobs {
        let uid = doc.file_unique_id.clone().unwrap_or_else(|| doc.file_id.clone());
        let spec = crate::staff::jobs::JobSpec {
            kind: crate::staff::jobs::JobKind::BatchParse,
            chat_id,
            locale: loc,
            payload: serde_json::json!({
                "file_id": doc.file_id,
                "uid": uid,
                "date": msg.date,
                "doc_kind": if kind == document::DocKind::Json { "json" } else { "txt" },
            }),
            dedupe_key: format!("batch_parse:{uid}:{chat_id}"),
            initial_text: super::render::job_stage(loc, 1, 3, super::render::StageName::CheckingFile),
        };
        return match jobs.enqueue(spec).await {
            Ok(reply) => vec![reply],
            Err(e) => {
                log::warn!("could not enqueue a batch parse: {e}");
                vec![Reply::text(chat_id, failure(loc, Failure::Internal))]
            }
        };
    }
    let Some(staff) = ctx.staff.as_ref() else {
        return vec![Reply::text(chat_id, failure(loc, Failure::Internal))];
    };
    let api = staff.api();
    let bytes = match api.get_file(&doc.file_id).await {
        Ok(info) => match api.download_file(&info).await {
            Ok(bytes) => bytes,
            Err(e) => {
                log::warn!("batch download failed: {e}");
                return vec![Reply::text(chat_id, failure(loc, Failure::classify(&e.to_string())))];
            }
        },
        Err(e) => {
            log::warn!("batch file lookup failed: {e}");
            return vec![Reply::text(chat_id, failure(loc, Failure::classify(&e.to_string())))];
        }
    };
    let parsed = match document::parse_document(kind, &bytes) {
        Ok(parsed) => parsed,
        Err(DocError::TooLarge) => return vec![Reply::text(chat_id, too_large(loc))],
        Err(DocError::NotUtf8) => return vec![Reply::text(chat_id, not_utf8(loc))],
        Err(DocError::Invalid(message)) => {
            log::warn!("batch parse failed: {message}");
            return vec![Reply::text(chat_id, failure(loc, Failure::FileUnreadable))];
        }
    };
    let uid = doc.file_unique_id.clone().unwrap_or_else(|| doc.file_id.clone());
    let report = match document::enqueue_document(pool, chat_id, &uid, msg.date, parsed).await {
        Ok(report) => report,
        Err(e) => {
            log::warn!("batch enqueue failed: {e}");
            return vec![Reply::text(chat_id, failure(loc, Failure::Internal))];
        }
    };
    MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_batch_upload", "intake", &uid, None, chat_id).await;
    let text = receipt::batch_text(loc, BatchView::Report(&report), false);
    let counts = intake_repo::batch_counts(pool, &report.prefix).await.unwrap_or_default();
    let handles = batch_handles(pool, chat_id, &report.prefix, &counts).await;
    let keyboard = receipt::batch_keyboard(loc, &handles);
    vec![Reply::BatchReceipt { chat_id, key_prefix: report.prefix, text, keyboard, final_: false }]
}

/// Store one short handle for a batch button and return its token.
async fn batch_handle(pool: &SqlitePool, kind: &str, prefix: &str, chat_id: i64) -> Option<String> {
    // Reuse the handle this chat already has for this action, so repeated summary edits do not pile up rows.
    if let Ok(Some(token)) = sqlx::query_scalar::<_, String>(
        "SELECT token FROM mm_staff_handles WHERE kind=? AND target_id=? AND chat_id=? ORDER BY created_at DESC LIMIT 1",
    )
    .bind(kind)
    .bind(prefix)
    .bind(chat_id)
    .fetch_optional(pool)
    .await
    {
        return Some(token);
    }
    let token = format!("b{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    sqlx::query("INSERT INTO mm_staff_handles (token, kind, target_id, chat_id, created_at) VALUES (?, ?, ?, ?, ?)")
        .bind(&token)
        .bind(kind)
        .bind(prefix)
        .bind(chat_id)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .ok()?;
    Some(token)
}

/// The handles a batch summary's buttons need, given its current counts. Only actions that apply get a handle.
pub(crate) async fn batch_handles(pool: &SqlitePool, chat_id: i64, prefix: &str, counts: &IntakeCounts) -> BatchHandles {
    let mut handles = BatchHandles::default();
    if counts.total_open() > 0 {
        handles.cancel = batch_handle(pool, "batch_cancel", prefix, chat_id).await;
    }
    if counts.cancelled > 0 && counts.total_open() == 0 {
        handles.resume = batch_handle(pool, "batch_resume", prefix, chat_id).await;
    }
    if counts.failed > 0 {
        handles.retry = batch_handle(pool, "batch_retry", prefix, chat_id).await;
    }
    handles
}

/// The batch prefix behind a control button's short handle.
pub(crate) async fn resolve_handle(pool: &SqlitePool, kind: &str, token: &str) -> Option<String> {
    sqlx::query_scalar("SELECT target_id FROM mm_staff_handles WHERE token=? AND kind=?")
        .bind(token)
        .bind(kind)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
}

/// Apply a Cancel remaining, Resume or Retry failed tap and return the summary's new text and buttons.
pub(crate) async fn apply_control(
    pool: &SqlitePool,
    chat_id: i64,
    action: &str,
    prefix: &str,
    loc: Locale,
) -> (String, Option<crate::telegram::types::Keyboard>) {
    match action {
        "cancel" => {
            let _ = intake_repo::cancel_remaining(pool, prefix).await;
        }
        "resume" => {
            let _ = intake_repo::resume_cancelled(pool, prefix).await;
        }
        "retry" => {
            let _ = intake_repo::retry_failed_batch(pool, prefix).await;
        }
        _ => {}
    }
    let counts = intake_repo::batch_counts(pool, prefix).await.unwrap_or_default();
    let text = receipt::batch_text(loc, BatchView::Counts(&counts), false);
    let handles = batch_handles(pool, chat_id, prefix, &counts).await;
    (text, receipt::batch_keyboard(loc, &handles))
}
