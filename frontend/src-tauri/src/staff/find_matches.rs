//! "Find matches" for one profile, from the staff bot.
//!
//! The scoring runs once (limit 50) and the ids and scores are cached behind a short handle, so paging shows eight
//! rows per page without rescoring. Each row carries the candidate's full name, score, eligibility, top strengths
//! and concerns, and buttons for the dimension breakdown, creating the match, and opening the profile.

use chrono::Utc;
use matchmaking_core::autonomy::Actor;
use matchmaking_core::Locale;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::render::{esc, failed, stale_button};
use crate::mm::match_commands::create_match_as;
use crate::mm::repository::MmRepository;
use crate::mm::rules_commands::{find_matches_with_total, MatchCandidate};
use crate::telegram::types::{button, Keyboard, Reply};

const PER_PAGE: usize = 8;

#[derive(Serialize, Deserialize)]
struct FindCache {
    profile_id: String,
    rule_set_id: String,
    candidates: Vec<MatchCandidate>,
}

async fn make_token(pool: &SqlitePool, target: &str, chat_id: i64) -> Result<String, String> {
    let token = format!("f{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    sqlx::query("INSERT INTO mm_staff_handles (token, kind, target_id, chat_id, created_at) VALUES (?, 'findmatch', ?, ?, ?)")
        .bind(&token)
        .bind(target)
        .bind(chat_id)
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(token)
}

async fn load_cache(pool: &SqlitePool, token: &str) -> Option<FindCache> {
    let raw: Option<String> = sqlx::query_scalar("SELECT target_id FROM mm_staff_handles WHERE token = ? AND kind = 'findmatch'")
        .bind(token)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    raw.and_then(|raw| serde_json::from_str(&raw).ok())
}

async fn make_profile_token(pool: &SqlitePool, profile_id: &str, chat_id: i64) -> Result<String, String> {
    let token = format!("g{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    sqlx::query("INSERT INTO mm_staff_handles (token, kind, target_id, chat_id, created_at) VALUES (?, 'findprofile', ?, ?, ?)")
        .bind(&token)
        .bind(profile_id)
        .bind(chat_id)
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(token)
}

pub async fn profile_of(pool: &SqlitePool, token: &str) -> Option<String> {
    sqlx::query_scalar("SELECT target_id FROM mm_staff_handles WHERE token = ? AND kind = 'findprofile'")
        .bind(token)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
}

fn name_of(candidate: &MatchCandidate) -> String {
    candidate.summary.name.clone().unwrap_or_else(|| candidate.summary.id.chars().take(8).collect())
}

/// Start the flow: the only active rule set is used directly; several show a picker.
pub async fn start(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let rules = MmRepository::list_rule_sets(pool, false).await.unwrap_or_default();
    match rules.as_slice() {
        [] => vec![Reply::text(chat_id, loc.pick("No active rule set is configured.", "هیچ مجموعه قوانین فعالی تنظیم نشده است.").to_string())],
        [(rule, _)] => run(pool, profile_id, &rule.id, chat_id, loc).await,
        _ => {
            let token = match make_profile_token(pool, profile_id, chat_id).await {
                Ok(token) => token,
                Err(error) => return vec![Reply::text(chat_id, failed(loc, &error))],
            };
            let mut keyboard: Keyboard = Vec::new();
            for (rule, _) in &rules {
                keyboard.push(vec![button(rule.name.clone(), format!("fm:rs:{token}:{}", rule.id))]);
            }
            keyboard.push(vec![button(loc.pick("Back to profile", "بازگشت به پروفایل"), format!("pr:open:{profile_id}"))]);
            let text = match loc {
                Locale::En => "<b>Find matches</b>\nChoose a rule set.".to_string(),
                Locale::Fa => "<b>یافتن افراد متناسب</b>\nیک مجموعه قوانین را انتخاب کنید.".to_string(),
            };
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
    }
}

pub async fn run(pool: &SqlitePool, profile_id: &str, rule_set_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let (candidates, _total) = match find_matches_with_total(pool, profile_id, rule_set_id, Some(50), false).await {
        Ok(result) => result,
        Err(error) if error == crate::mm::match_commands::gender_missing_text(Locale::En) =>
            return vec![Reply::text(chat_id, crate::mm::match_commands::gender_missing_text(loc))],
        Err(error) => return vec![Reply::text(chat_id, failed(loc, &error))],
    };
    let cache = FindCache { profile_id: profile_id.to_string(), rule_set_id: rule_set_id.to_string(), candidates };
    let raw = match serde_json::to_string(&cache) {
        Ok(raw) => raw,
        Err(error) => return vec![Reply::text(chat_id, failed(loc, &error.to_string()))],
    };
    let token = match make_token(pool, &raw, chat_id).await {
        Ok(token) => token,
        Err(error) => return vec![Reply::text(chat_id, failed(loc, &error))],
    };
    page_view(pool, &token, 0, chat_id, loc).await
}

pub async fn page_view(pool: &SqlitePool, token: &str, page: usize, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let Some(cache) = load_cache(pool, token).await else {
        return vec![Reply::text(chat_id, stale_button(loc))];
    };
    let total = cache.candidates.len();
    let total_pages = total.div_ceil(PER_PAGE).max(1);
    let page = page.min(total_pages - 1);
    let start = page * PER_PAGE;
    let slice = &cache.candidates[start..total.min(start + PER_PAGE)];
    let profile_name = MmRepository::get_profile(pool, &cache.profile_id)
        .await
        .ok()
        .flatten()
        .and_then(|stored| match stored.profile.get("full_name") {
            Some(matchmaking_core::Value::Text(text)) => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_else(|| cache.profile_id.chars().take(8).collect());
    let mut text = match loc {
        Locale::En => format!("<b>Matches for {}</b> — {} candidate(s), page {}/{}\n", esc(&profile_name), total, page + 1, total_pages),
        Locale::Fa => format!("<b>افراد متناسب با {}</b> — {} نامزد، صفحهٔ {}/{}\n", esc(&profile_name), total, page + 1, total_pages),
    };
    let mut keyboard: Keyboard = Vec::new();
    for (offset, candidate) in slice.iter().enumerate() {
        let index = start + offset;
        let name = name_of(candidate);
        let score = candidate.score.map(|s| format!("{s:.0}")).unwrap_or_else(|| "—".into());
        let eligibility = if candidate.eligible {
            loc.pick("eligible", "واجد شرایط")
        } else if candidate.needs_info {
            loc.pick("needs information", "نیازمند اطلاعات")
        } else {
            loc.pick("excluded", "کنار گذاشته‌شده")
        };
        text.push_str(&format!("• <b>{}</b> — {} · {}\n", esc(&name), score, eligibility));
        if let Some(strength) = candidate.strengths.first() {
            text.push_str(&format!("  + {}\n", esc(strength)));
        }
        if let Some(concern) = candidate.concerns.first() {
            text.push_str(&format!("  − {}\n", esc(concern)));
        }
        keyboard.push(vec![
            button(loc.pick("Score", "امتیاز"), format!("fm:s:{token}:{index}")),
            button(loc.pick("Create match", "ثبت فرد متناسب"), format!("fm:c:{token}:{index}")),
            button(loc.pick("Open", "باز کردن"), format!("pr:open:{}", candidate.summary.id)),
        ]);
    }
    if total_pages > 1 {
        let mut nav = Vec::new();
        if page > 0 {
            nav.push(button("◀", format!("fm:p:{token}:{}", page - 1)));
        }
        if page + 1 < total_pages {
            nav.push(button("▶", format!("fm:p:{token}:{}", page + 1)));
        }
        if !nav.is_empty() {
            keyboard.push(nav);
        }
    }
    keyboard.push(vec![button(loc.pick("Back to profile", "بازگشت به پروفایل"), format!("pr:open:{}", cache.profile_id))]);
    vec![Reply::with_keyboard(chat_id, text, keyboard)]
}

pub async fn score(pool: &SqlitePool, token: &str, index: usize, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let Some(cache) = load_cache(pool, token).await else {
        return vec![Reply::text(chat_id, stale_button(loc))];
    };
    let Some(candidate) = cache.candidates.get(index) else {
        return vec![Reply::text(chat_id, stale_button(loc))];
    };
    let text = super::matches::score_breakdown(pool, &cache.profile_id, &cache.rule_set_id, &candidate.summary.id, loc).await;
    vec![Reply::text(chat_id, text)]
}

pub async fn create(pool: &SqlitePool, token: &str, index: usize, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let Some(cache) = load_cache(pool, token).await else {
        return vec![Reply::text(chat_id, stale_button(loc))];
    };
    let Some(candidate) = cache.candidates.get(index) else {
        return vec![Reply::text(chat_id, stale_button(loc))];
    };
    match create_match_as(pool, &cache.profile_id, &candidate.summary.id, &cache.rule_set_id, Some(&cache.profile_id), loc, Actor::Matchmaker).await {
        Ok(id) => {
            MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_create_match", "match", &id, None, chat_id).await;
            match super::matches::card(pool, &id, chat_id, loc).await {
                Ok((text, keyboard)) => vec![Reply::with_keyboard(chat_id, text, keyboard)],
                Err(error) => vec![Reply::text(chat_id, error)],
            }
        }
        Err(error) => vec![Reply::text(chat_id, failed(loc, &error))],
    }
}
