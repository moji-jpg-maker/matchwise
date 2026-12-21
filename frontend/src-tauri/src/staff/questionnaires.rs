//! Questionnaires from the profile card: assign a non-archived instrument and read the responses. Scores are shown
//! in a ten-minute ephemeral message and audited by response id only.

use chrono::Utc;
use matchmaking_core::autonomy::Actor;
use matchmaking_core::Locale;
use sqlx::SqlitePool;

use super::render::esc;
use crate::mm::repository::MmRepository;
use crate::telegram::types::{button, Keyboard, Reply};

async fn make_token(pool: &SqlitePool, kind: &str, target: &str, chat_id: i64) -> Result<String, String> {
    let token = format!("{}{}", &kind[..1.min(kind.len())], &uuid::Uuid::new_v4().simple().to_string()[..12]);
    sqlx::query("INSERT INTO mm_staff_handles (token, kind, target_id, chat_id, created_at) VALUES (?, ?, ?, ?, ?)")
        .bind(&token)
        .bind(kind)
        .bind(target)
        .bind(chat_id)
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(token)
}

async fn resolve_token(pool: &SqlitePool, kind: &str, token: &str) -> Option<String> {
    sqlx::query_scalar("SELECT target_id FROM mm_staff_handles WHERE token=? AND kind=?")
        .bind(token)
        .bind(kind)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
}

pub async fn assign_list(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> (String, Keyboard) {
    assign_page(pool, profile_id, chat_id, loc, 0).await
}

pub(super) async fn assign_page(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale, requested: usize) -> (String, Keyboard) {
    let instruments = crate::questionnaires::commands::list_instruments(pool, Some(false), Some(loc.code().to_string()))
        .await
        .unwrap_or_default();
    let mut text = match loc {
        Locale::En => "<b>Assign a questionnaire</b>\n".to_string(),
        Locale::Fa => "<b>اختصاص پرسشنامه</b>\n".to_string(),
    };
    let mut keyboard: Keyboard = Vec::new();
    let latest = instruments.iter().filter(|instrument| instrument.is_latest).collect::<Vec<_>>();
    let page = crate::telegram::home::Page::new(requested, latest.len());
    for instrument in latest.into_iter().skip(page.range().start).take(page.range().len()) {
        text.push_str(&format!("• {}\n", esc(&instrument.instrument.name)));
        let target = format!("{profile_id}|{}", instrument.instrument.key);
        if let Ok(token) = make_token(pool, "qassign", &target, chat_id).await {
            keyboard.push(vec![button(instrument.instrument.name.clone(), format!("qn:a:{token}"))]);
        }
    }
    keyboard.extend(page.controls_with(loc, |page| format!("qn:as:{profile_id}:{page}")));
    keyboard.push(vec![button(loc.pick("Back to card", "بازگشت به کارت"), format!("pr:open:{profile_id}"))]);
    (text, keyboard)
}

pub async fn assign(pool: &SqlitePool, token: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let Some(target) = resolve_token(pool, "qassign", token).await else {
        return vec![super::render::stale_reply(chat_id, loc)];
    };
    let Some((profile_id, key)) = target.split_once('|') else {
        return vec![super::render::stale_reply(chat_id, loc)];
    };
    match crate::questionnaires::commands::assign(pool, profile_id, key, Some(loc.code().to_string())).await {
        Ok(result) => {
            MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_questionnaire_assigned", "profile", profile_id, Some(key), chat_id).await;
            let text = match loc {
                Locale::En => format!(
                    "Assigned. Notified on Telegram: {}.",
                    if result.notified { "yes" } else { "no" }
                ),
                Locale::Fa => format!(
                    "اختصاص یافت. اطلاع در تلگرام: {}.",
                    if result.notified { "بله" } else { "خیر" }
                ),
            };
            vec![Reply::text(chat_id, text)]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

pub async fn responses(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> (String, Keyboard) {
    responses_page(pool, profile_id, chat_id, loc, 0).await
}

pub(super) async fn responses_page(pool: &SqlitePool, profile_id: &str, _chat_id: i64, loc: Locale, requested: usize) -> (String, Keyboard) {
    let rows = crate::questionnaires::commands::profile_responses(pool, profile_id, Some(loc.code().to_string()))
        .await
        .unwrap_or_default();
    let mut text = match loc {
        Locale::En => format!("<b>Questionnaire responses</b> ({})\n", rows.len()),
        Locale::Fa => format!("<b>پاسخ‌های پرسشنامه</b> ({})\n", rows.len()),
    };
    let mut keyboard: Keyboard = Vec::new();
    let page = crate::telegram::home::Page::new(requested, rows.len());
    for row in rows.iter().skip(page.range().start).take(page.range().len()) {
        text.push_str(&format!(
            "• {} — {} {}/{}\n  {} → {}\n",
            esc(&row.instrument_name),
            esc(&row.status),
            row.answered,
            row.total,
            esc(&row.assigned_at),
            esc(row.completed_at.as_deref().unwrap_or("-")),
        ));
        if !row.scores.is_empty() {
            keyboard.push(vec![button(loc.pick("Scores", "امتیازها"), format!("qn:s:{}", row.id))]);
        }
    }
    keyboard.extend(page.controls_with(loc, |page| format!("qn:r:{profile_id}:{page}")));
    keyboard.push(vec![button(loc.pick("Back to card", "بازگشت به کارت"), format!("pr:open:{profile_id}"))]);
    (text, keyboard)
}

pub async fn scores(pool: &SqlitePool, response_id: i64, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let Ok(Some(row)) = crate::questionnaires::repo::get_response(pool, response_id).await else {
        return vec![super::render::stale_reply(chat_id, loc)];
    };
    let rows = crate::questionnaires::commands::profile_responses(pool, &row.profile_id, Some(loc.code().to_string()))
        .await
        .unwrap_or_default();
    let Some(view) = rows.into_iter().find(|r| r.id == response_id) else {
        return vec![super::render::stale_reply(chat_id, loc)];
    };
    if view.scores.is_empty() {
        return vec![Reply::text(chat_id, loc.pick("No scores yet.", "هنوز امتیازی نیست.").to_string())];
    }
    let mut text = match loc {
        Locale::En => format!("<b>{}</b>\n", esc(&view.instrument_name)),
        Locale::Fa => format!("<b>{}</b>\n", esc(&view.instrument_name)),
    };
    for score in &view.scores {
        text.push_str(&format!("• {}: {:.2}\n", esc(&score.label), score.value));
    }
    MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_view_responses", "profile", &row.profile_id, Some(&response_id.to_string()), chat_id).await;
    vec![Reply::Ephemeral { chat_id, text, delete_after_secs: 600 }]
}
