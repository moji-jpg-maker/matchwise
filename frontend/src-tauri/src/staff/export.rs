//! Data exports: the warning, then the files. A file passes through Telegram's servers, so nothing is sent before
//! the operator confirms. The audit records the kind only.

use matchmaking_core::autonomy::Actor;
use matchmaking_core::Locale;
use sqlx::SqlitePool;

use crate::mm::repository::MmRepository;
use crate::telegram::types::{button, Keyboard, Reply};

use super::render::{failure, Failure};

pub fn warning(loc: Locale) -> (String, Keyboard) {
    let text = match loc {
        Locale::En => "<b>Export</b>\nThe file passes through Telegram's servers. Continue?".to_string(),
        Locale::Fa => "<b>خروجی</b>\nفایل از سرورهای تلگرام عبور می‌کند. ادامه می‌دهید؟".to_string(),
    };
    let keyboard = vec![
        vec![button(loc.pick("Outcomes", "نتایج"), "ex:ok:outcomes"), button(loc.pick("Exposure", "نمایش"), "ex:ok:exposure")],
        vec![button(loc.pick("Readiness", "آمادگی"), "ex:ok:readiness")],
        vec![button(super::render::back_label(loc), "home:back")],
    ];
    (text, keyboard)
}

pub async fn send(pool: &SqlitePool, chat_id: i64, which: &str, loc: Locale) -> Vec<Reply> {
    let mut out = Vec::new();
    match which {
        "outcomes" => match crate::mm::export_commands::build_export(pool).await {
            Ok(doc) => {
                out.push(Reply::document(chat_id, doc.csv.clone().into_bytes(), "outcomes.csv".to_string(), loc.pick("Outcomes (CSV)", "نتایج (CSV)").to_string()));
                let json = serde_json::to_vec_pretty(&doc).unwrap_or_default();
                out.push(Reply::document(chat_id, json, "outcomes.json".to_string(), loc.pick("Outcomes (JSON)", "نتایج (JSON)").to_string()));
            }
            Err(error) => {
                log::warn!("export outcomes failed: {error}");
                return vec![Reply::text(chat_id, failure(loc, Failure::classify(&error)))];
            }
        },
        "exposure" => match crate::mm::exposure_commands::exposure_summary(pool).await {
            Ok(summary) => {
                let bytes = serde_json::to_vec_pretty(&summary).unwrap_or_default();
                out.push(Reply::document(chat_id, bytes, "exposure.json".to_string(), loc.pick("Exposure", "نمایش").to_string()));
            }
            Err(error) => {
                log::warn!("export exposure failed: {error}");
                return vec![Reply::text(chat_id, failure(loc, Failure::classify(&error)))];
            }
        },
        "readiness" => match crate::mm::exposure_commands::ranking_readiness(pool).await {
            Ok(readiness) => {
                let bytes = serde_json::to_vec_pretty(&readiness).unwrap_or_default();
                out.push(Reply::document(chat_id, bytes, "readiness.json".to_string(), loc.pick("Ranking readiness", "آمادگی رتبه‌بندی").to_string()));
            }
            Err(error) => {
                log::warn!("export readiness failed: {error}");
                return vec![Reply::text(chat_id, failure(loc, Failure::classify(&error)))];
            }
        },
        _ => return vec![Reply::text(chat_id, super::render::stale_button(loc))],
    }
    MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_export", "dataset", "export", Some(which), chat_id).await;
    out
}
