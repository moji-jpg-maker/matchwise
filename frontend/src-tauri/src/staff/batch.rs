//! Document intake from the staff bot: a `.txt` or `.json` file becomes a batch of queue rows and one summary
//! message. The file is checked for kind, size and UTF-8 before anything is written; a refusal leaves the queue
//! untouched. The audit records the file's stable id, never its contents.

use matchmaking_core::Locale;
use matchmaking_core::autonomy::Actor;
use sqlx::SqlitePool;

use super::render::{failure, Failure};
use crate::intake::document::{self, DocError, MAX_DOCUMENT_BYTES};
use crate::intake::receipt::{self, BatchView};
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
    vec![Reply::BatchReceipt { chat_id, key_prefix: report.prefix, text }]
}
