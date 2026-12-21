//! The staff oversight screens kept from the earlier draft, condensed: the intake summary (with retry, duplicates and
//! the leftover-suggestion queue) and profile search, a card with provenance and masking, and a reveal that is a
//! separate short-lived message.
//!
//! Counts and enum values only where a value is not the operator's to see; a sensitive value is masked until the
//! operator taps Reveal, and the reveal is audited by field name only.

use chrono::Utc;
use matchmaking_core::{Locale, Value, NEVER_SHARED};
use sqlx::SqlitePool;

use super::render::esc;
use crate::ai::service::{decide_suggestion_as, Decision};
use crate::intake::repo as intake_repo;
use crate::mm::repository::{MmRepository, StoredProfile};
use crate::telegram::types::{button, Keyboard};

fn back(locale: Locale) -> Vec<crate::telegram::types::InlineButton> {
    vec![button(super::render::back_label(locale), "home:back")]
}

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

// ------------------------------------------------------------------ intake

pub async fn intake_summary(pool: &SqlitePool, locale: Locale) -> String {
    let c = intake_repo::counts(pool).await.unwrap_or_default();
    let calls = intake_repo::calls_today(pool).await.unwrap_or(0);
    match locale {
        Locale::En => format!(
            "<b>Intake</b>\nCollecting: {}\nQueued: {}\nDone: {}\nFailed: {}\nPhotos without text (not saved): {}\nDuplicate: {}\nModel calls today: {}",
            c.collecting, c.queued, c.done, c.failed, c.orphan, c.duplicate, calls
        ),
        Locale::Fa => format!(
            "<b>ورودی‌ها</b>\nدر حال جمع‌آوری: {}\nدر صف: {}\nانجام‌شده: {}\nناموفق: {}\nعکس بدون متن (ذخیره‌نشده): {}\nتکراری: {}\nفراخوان مدل امروز: {}",
            c.collecting, c.queued, c.done, c.failed, c.orphan, c.duplicate, calls
        ),
    }
}

pub fn intake_keyboard(locale: Locale) -> Keyboard {
    let retry = locale.pick("Retry failed", "تلاش دوباره").to_string();
    let dups = locale.pick("Duplicates", "تکراری‌ها").to_string();
    let leftover = locale.pick("Leftover suggestions", "پیشنهادهای باقی‌مانده").to_string();
    vec![
        vec![button(retry, "intake:retry"), button(dups, "intake:dups")],
        vec![button(leftover, "intake:leftover")],
        back(locale),
    ]
}

pub async fn retry_failed(pool: &SqlitePool, locale: Locale) -> String {
    let n = intake_repo::retry_failed(pool).await.unwrap_or(0);
    match locale {
        Locale::En => format!("Requeued {n} failed bundle(s)."),
        Locale::Fa => format!("{n} مورد ناموفق دوباره در صف قرار گرفت."),
    }
}

pub async fn duplicates(pool: &SqlitePool, locale: Locale) -> (String, Keyboard) {
    let flags = intake_repo::open_flags(pool).await.unwrap_or_default();
    if flags.is_empty() {
        let text = locale.pick("No open duplicates.", "تکراری باز وجود ندارد.").to_string();
        return (text, vec![back(locale)]);
    }
    let mut text = match locale {
        Locale::En => format!("<b>{} open duplicate(s)</b>\n", flags.len()),
        Locale::Fa => format!("<b>{} تکراری باز</b>\n", flags.len()),
    };
    let mut rows = Vec::new();
    for flag in flags.iter().take(5) {
        text.push_str(&format!(
            "• {} ↔ {} ({})\n",
            short(&flag.profile_id),
            short(&flag.other_profile_id),
            esc(&flag.reason)
        ));
        rows.push(vec![
            button(locale.pick("Resolve", "حل شد"), format!("intake:dup:{}:r", flag.id)),
            button(locale.pick("Archive other", "بایگانی دیگری"), format!("intake:dup:{}:a", flag.id)),
        ]);
        rows.push(vec![button(
            locale.pick("Archive this", "بایگانی این یکی"),
            format!("intake:dup:{}:t", flag.id),
        )]);
    }
    rows.push(back(locale));
    (text, rows)
}

/// Which side of a duplicate pair to archive, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DupAction {
    Resolve,
    ArchiveOther,
    ArchiveThis,
}

pub async fn resolve_duplicate(pool: &SqlitePool, flag_id: i64, action: DupAction, chat_id: i64, locale: Locale) -> String {
    let Some(flag) = intake_repo::get_flag(pool, flag_id).await.ok().flatten() else {
        return super::render::stale_button(locale);
    };
    let archived = match action {
        DupAction::ArchiveOther => Some(&flag.other_profile_id),
        DupAction::ArchiveThis => Some(&flag.profile_id),
        DupAction::Resolve => None,
    };
    if let Some(target) = archived {
        let _ = MmRepository::set_status(pool, target, "archived").await;
        MmRepository::audit_as_staff(pool, matchmaking_core::autonomy::Actor::Operator, "staff_duplicate_archive", "profile", target, None, chat_id).await;
    }
    let _ = intake_repo::resolve_flag(pool, flag_id).await;
    MmRepository::audit_as_staff(pool, matchmaking_core::autonomy::Actor::Operator, "staff_duplicate_resolved", "profile", &flag.profile_id, None, chat_id).await;
    match locale {
        Locale::En => "Duplicate resolved.".to_string(),
        Locale::Fa => "تکراری حل شد.".to_string(),
    }
}

pub async fn leftover(pool: &SqlitePool, locale: Locale) -> (String, Keyboard) {
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, field, kind FROM mm_ai_suggestions WHERE status='pending' ORDER BY id DESC LIMIT 5",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    if rows.is_empty() {
        let text = locale.pick("No leftover suggestions.", "پیشنهاد باقی‌مانده‌ای نیست.").to_string();
        return (text, vec![back(locale)]);
    }
    let mut text = match locale {
        Locale::En => "<b>Leftover suggestions</b>\n".to_string(),
        Locale::Fa => "<b>پیشنهادهای باقی‌مانده</b>\n".to_string(),
    };
    let mut buttons = Vec::new();
    for (id, field, kind) in &rows {
        text.push_str(&format!("• {} ({})\n", esc(field), esc(kind)));
        buttons.push(vec![
            button(locale.pick("Accept", "پذیرش"), format!("sug:{id}:a")),
            button(locale.pick("Verify", "تأیید"), format!("pr:sugv:{id}")),
        ]);
        buttons.push(vec![
            button(locale.pick("Edit & accept", "ویرایش و پذیرش"), format!("pr:suge:{id}")),
            button(locale.pick("Reject", "رد"), format!("sug:{id}:r")),
        ]);
    }
    buttons.push(back(locale));
    (text, buttons)
}

pub async fn decide_leftover(pool: &SqlitePool, id: i64, accept: bool, chat_id: i64, locale: Locale) -> String {
    let decision = if accept { Decision::Accept } else { Decision::Reject };
    match decide_suggestion_as(pool, matchmaking_core::autonomy::Actor::Operator, id, decision, locale).await {
        Ok(()) => {
            MmRepository::audit_as_staff(pool, matchmaking_core::autonomy::Actor::Operator, "staff_suggestion_decided", "suggestion", &id.to_string(), None, chat_id).await;
            match locale {
                Locale::En => "Suggestion handled.".to_string(),
                Locale::Fa => "پیشنهاد بررسی شد.".to_string(),
            }
        }
        Err(error) => super::render::failed(locale, &error),
    }
}

// ------------------------------------------------------------------ profiles

fn value_text(value: &Value) -> String {
    match value {
        Value::Text(text) => text.clone(),
        Value::Num(n) => {
            if n.fract() == 0.0 {
                format!("{}", *n as i64)
            } else {
                n.to_string()
            }
        }
        Value::Bool(b) => (if *b { "yes" } else { "no" }).to_string(),
        Value::List(items) => items.join(", "),
        Value::Records(rows) => format!("{} entr{}", rows.len(), if rows.len() == 1 { "y" } else { "ies" }),
    }
}

fn provenance_badge(source: matchmaking_core::Provenance) -> &'static str {
    use matchmaking_core::Provenance;
    match source {
        Provenance::User => "candidate",
        Provenance::Matchmaker => "matchmaker",
        Provenance::Questionnaire => "questionnaire",
        Provenance::AiInferred => "AI",
        Provenance::RuleExtracted => "rule",
    }
}

fn full_name(profile: &StoredProfile) -> String {
    match profile.profile.get("full_name") {
        Some(Value::Text(text)) if !text.trim().is_empty() => text.clone(),
        _ => "(unnamed)".to_string(),
    }
}

fn matches(profile: &StoredProfile, query: &str) -> bool {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return true;
    }
    profile.profile.fields.values().any(|entry| value_text(&entry.value).to_lowercase().contains(&needle))
}

/// Store a search query behind a short handle so the page buttons keep the search without a long callback.
async fn find_handle(pool: &SqlitePool, query: &str, chat_id: i64) -> Result<String, String> {
    let token = format!("f{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    sqlx::query("INSERT INTO mm_staff_handles (token, kind, target_id, chat_id, created_at) VALUES (?, 'find', ?, ?, ?)")
        .bind(&token)
        .bind(query)
        .bind(chat_id)
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(token)
}

/// The query behind a find handle, so a page tap re-runs the same search.
pub async fn find_query(pool: &SqlitePool, token: &str) -> Option<String> {
    sqlx::query_scalar("SELECT target_id FROM mm_staff_handles WHERE token=? AND kind='find'")
        .bind(token)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
}

/// Store a typed search text behind a short handle so "Add as new profile" can enqueue it later.
pub async fn store_intake_text(pool: &SqlitePool, chat_id: i64, message_id: i64, text: &str) -> Result<String, String> {
    let token = format!("t{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    let target = serde_json::json!({"message_id": message_id, "text": text}).to_string();
    sqlx::query("INSERT INTO mm_staff_handles (token, kind, target_id, chat_id, created_at) VALUES (?, 'intake_text', ?, ?, ?)")
        .bind(&token)
        .bind(&target)
        .bind(chat_id)
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(token)
}

/// The message id and text behind an `intake_text` handle, for the "Add as new profile" tap.
pub async fn take_intake_text(pool: &SqlitePool, token: &str) -> Option<(i64, String)> {
    let target: Option<String> = sqlx::query_scalar("SELECT target_id FROM mm_staff_handles WHERE token=? AND kind='intake_text'")
        .bind(token)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    let value: serde_json::Value = serde_json::from_str(&target?).ok()?;
    Some((value.get("message_id")?.as_i64()?, value.get("text")?.as_str()?.to_string()))
}

/// Show the search results, creating the handle the page buttons need. When `add_new` carries an intake handle the
/// results gain an "Add as new profile" row.
pub async fn find_screen(pool: &SqlitePool, query: &str, page: usize, chat_id: i64, locale: Locale, add_new: Option<&str>) -> (String, Keyboard) {
    let token = find_handle(pool, query, chat_id).await.ok();
    find(pool, query, page, token.as_deref(), locale, add_new).await
}

pub async fn find(pool: &SqlitePool, query: &str, page: usize, nav_token: Option<&str>, locale: Locale, add_new: Option<&str>) -> (String, Keyboard) {
    let profiles = MmRepository::list_profiles(pool, false).await.unwrap_or_default();
    let hits: Vec<&StoredProfile> = profiles.iter().filter(|p| matches(p, query)).collect();
    let per_page = 8;
    let total_pages = hits.len().div_ceil(per_page).max(1);
    let page = page.min(total_pages - 1);
    let start = page * per_page;
    let slice = &hits[start..hits.len().min(start + per_page)];
    let mut text = match locale {
        Locale::En => format!("<b>Profiles</b> — {} match(es), page {}/{}\n", hits.len(), page + 1, total_pages),
        Locale::Fa => format!("<b>پروفایل‌ها</b> — {} نتیجه، صفحهٔ {}/{}\n", hits.len(), page + 1, total_pages),
    };
    let mut rows: Keyboard = Vec::new();
    for profile in slice {
        let name = full_name(profile);
        text.push_str(&format!("• {}\n", esc(&name)));
        rows.push(vec![button(name, format!("pr:open:{}", profile.profile.id))]);
    }
    if total_pages > 1 {
        let mut nav: Vec<crate::telegram::types::InlineButton> = Vec::new();
        if page > 0 {
            nav.push(button("◀", nav_target(nav_token, page - 1)));
        }
        if page + 1 < total_pages {
            nav.push(button("▶", nav_target(nav_token, page + 1)));
        }
        if !nav.is_empty() {
            rows.push(nav);
        }
    }
    if let Some(token) = add_new {
        rows.push(vec![button(
            locale.pick("➕ Add as new profile", "➕ افزودن به‌عنوان پروفایل تازه"),
            format!("it:add:{token}"),
        )]);
    }
    rows.push(back(locale));
    (text, rows)
}

/// The callback data for one page of a search, keeping the query handle when there is one.
fn nav_target(nav_token: Option<&str>, page: usize) -> String {
    match nav_token {
        Some(token) => format!("pr:find:{token}:{page}"),
        None => format!("pr:find:{page}"),
    }
}

/// Build a reveal handle: a short token that fits Telegram's 64-byte callback limit and maps back to one field.
async fn reveal_handle(pool: &SqlitePool, profile_id: &str, field: &str, chat_id: i64) -> Result<String, String> {
    let token = format!("r{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    let target = format!("{profile_id}|{field}");
    sqlx::query("INSERT INTO mm_staff_handles (token, kind, target_id, chat_id, created_at) VALUES (?, 'reveal', ?, ?, ?)")
        .bind(&token)
        .bind(&target)
        .bind(chat_id)
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(token)
}

/// The profile card. Sensitive and NEVER_SHARED values other than the name are masked with a Reveal button.
pub async fn card(pool: &SqlitePool, profile_id: &str, chat_id: i64, locale: Locale) -> Result<(String, Keyboard), String> {
    let Some(stored) = MmRepository::get_profile(pool, profile_id).await.map_err(|e| e.to_string())? else {
        return Err(super::render::stale_button(locale));
    };
    let reg = MmRepository::registry(pool).await.map_err(|e| e.to_string())?;
    let mut text = format!("<b>{}</b>\n", esc(&full_name(&stored)));
    let context = crate::telegram::engine::completion_ctx(pool, profile_id).await?;
    let report = stored.profile.completion_report(&reg, &context);
    if !report.is_complete() {
        text.push_str(&crate::telegram::render::completion_issue_list(&report, &reg, locale));
        text.push('\n');
    }
    if let Some(kind) = intake_repo::source_kind_for_profile(pool, profile_id).await? {
        text.push_str(&format!("{}: {}\n", locale.pick("Source", "منبع"), esc(&kind)));
    }
    let flags = intake_repo::flags_for_profile(pool, profile_id).await.unwrap_or_default();
    let mut duplicate_other: Option<String> = None;
    if let Some(flag) = flags.first() {
        let other = if flag.profile_id == profile_id { &flag.other_profile_id } else { &flag.profile_id };
        text.push_str(&format!("⚠️ {} {}\n", locale.pick("Possible duplicate of", "احتمال تکرار با"), short(other)));
        duplicate_other = Some(other.clone());
    }
    let mut buttons: Keyboard = Vec::new();
    // Group the fields by the same six sections the candidate wizard uses, so the card reads like the profile.
    for section in 0..6 {
        let mut header = false;
        for def in reg.defs() {
            if crate::telegram::registration::section_of(&def.key) != section {
                continue;
            }
            let Some(entry) = stored.profile.fields.get(&def.key) else { continue };
            if !header {
                text.push_str(&format!("\n<b>{}</b>\n", esc(crate::telegram::render::section_title(locale, section))));
                header = true;
            }
            let label = def.label_for(locale);
            let masked = def.key != "full_name" && (def.sensitive || NEVER_SHARED.contains(&def.key.as_str()));
            if masked {
                text.push_str(&format!("{}: ••• [{}]\n", esc(label), esc(provenance_badge(entry.source))));
                let token = reveal_handle(pool, profile_id, &def.key, chat_id).await?;
                buttons.push(vec![button(format!("Reveal {label}"), format!("pr:rev:{token}"))]);
            } else {
                text.push_str(&format!("{}: {} [{}]\n", esc(label), esc(&value_text(&entry.value)), esc(provenance_badge(entry.source))));
            }
        }
    }
    if let Some(other) = duplicate_other {
        buttons.push(vec![button(locale.pick("Open the other profile", "باز کردن پروفایل دیگر"), format!("pr:open:{other}"))]);
    }
    buttons.push(vec![
        button(locale.pick("Find matches", "یافتن تطبیق‌ها"), format!("fm:start:{profile_id}")),
        button(locale.pick("Matches", "تطبیق‌ها"), format!("mt:pf:{profile_id}")),
    ]);
    buttons.push(vec![
        button(locale.pick("Run agent", "اجرای دستیار هوشمند"), format!("ag:runnow:{profile_id}")),
        button(locale.pick("Questionnaires", "پرسشنامه‌ها"), format!("qn:as:{profile_id}")),
        button(locale.pick("Responses", "پاسخ‌ها"), format!("qn:r:{profile_id}")),
    ]);
    // Oversight actions: edit, photos, preferences, the Telegram link, undo, the intake note, status and delete.
    buttons.push(vec![
        button(locale.pick("Edit", "ویرایش"), format!("pr:edit:{profile_id}")),
        button(locale.pick("Photos", "عکس‌ها"), format!("pr:ph:{profile_id}")),
        button(locale.pick("View photos", "نمایش عکس‌ها"), format!("pr:pv:{profile_id}")),
    ]);
    buttons.push(vec![
        button(locale.pick("Preferences", "ترجیحات"), format!("pr:pref:{profile_id}")),
        button(locale.pick("Telegram link", "اتصال تلگرام"), format!("pr:link:{profile_id}")),
    ]);
    buttons.push(vec![button(locale.pick("Undo agent values", "برگرداندن مقادیر دستیار هوشمند"), format!("pr:undo:{profile_id}"))]);
    if crate::mm::intake_repo::IntakeRepo::note_for_profile(pool, profile_id).await.ok().flatten().is_some() {
        buttons.push(vec![button(locale.pick("Intake note", "یادداشت ورودی"), format!("pr:note:{profile_id}"))]);
    }
    if stored.status == "active" {
        buttons.push(vec![button(locale.pick("Archive", "بایگانی"), format!("pr:arc:{profile_id}"))]);
    } else {
        buttons.push(vec![button(locale.pick("Activate", "فعال‌سازی"), format!("pr:act:{profile_id}"))]);
    }
    buttons.push(vec![button(locale.pick("Delete", "حذف"), format!("pr:del:{profile_id}"))]);
    buttons.push(back(locale));
    Ok((text, buttons))
}

/// Resolve a reveal handle and return the value text. Audited by field name only.
pub async fn reveal(pool: &SqlitePool, token: &str, chat_id: i64, locale: Locale) -> Result<(String, String), String> {
    let target: Option<String> = sqlx::query_scalar("SELECT target_id FROM mm_staff_handles WHERE token=? AND kind='reveal'")
        .bind(token)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
    let Some(target) = target else { return Err(super::render::stale_button(locale)) };
    let Some((profile_id, field)) = target.split_once('|') else { return Err(super::render::stale_button(locale)) };
    let Some(stored) = MmRepository::get_profile(pool, profile_id).await.map_err(|e| e.to_string())? else {
        return Err(super::render::stale_button(locale));
    };
    let Some(entry) = stored.profile.fields.get(field) else { return Err(super::render::stale_button(locale)) };
    MmRepository::audit_as_staff(pool, matchmaking_core::autonomy::Actor::Operator, "staff_reveal", "profile", profile_id, Some(field), chat_id).await;
    let text = format!("{}: {}", esc(field), esc(&value_text(&entry.value)));
    Ok((text, field.to_string()))
}
