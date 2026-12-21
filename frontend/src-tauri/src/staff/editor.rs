//! The staff oversight editor: typed field edits, photos, preferences, the Telegram link, undoing an agent-applied
//! value, revealing the intake note, and handling a leftover suggestion. Every mutation is audited as the operator
//! with the staff chat id, and a value a person entered is never overwritten silently.
//!
//! Long identifiers travel in `mm_staff_handles`: a short token in the callback maps back to the profile and field
//! (or photo, or preference), keeping every callback under Telegram's 64 bytes.

use chrono::Utc;
use matchmaking_core::autonomy::Actor;
use matchmaking_core::{describe_preference_for, FieldKind, Locale, Provenance, Value};
use sqlx::SqlitePool;

use super::render::esc;
use crate::ai::service::{decide_suggestion_as, Decision as SuggestionDecision};
use crate::mm::autonomy_repo::AutonomyRepo;
use crate::mm::intake_repo::IntakeRepo;
use crate::mm::photo_repo::{self, PhotoRejection, PhotoRepo};
use crate::mm::repository::MmRepository;
use crate::telegram::fields;
use crate::telegram::types::{button, Keyboard, Message, Reply};
use crate::telegram::worker::Ctx;

// ------------------------------------------------------------------ handles

async fn make_token(pool: &SqlitePool, kind: &str, target: &str, chat_id: i64) -> Result<String, String> {
    let token = format!("{}{}", &kind[..1], &uuid::Uuid::new_v4().simple().to_string()[..12]);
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

// ------------------------------------------------------------------ field editing

/// The field picker: every field the profile already carries, one button each.
pub(crate) async fn open_edit(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> Result<(String, Keyboard), String> {
    let Some(stored) = MmRepository::get_profile(pool, profile_id).await.map_err(|e| e.to_string())? else {
        return Err(super::render::stale_button(loc));
    };
    let reg = MmRepository::registry(pool).await.map_err(|e| e.to_string())?;
    let mut rows: Keyboard = Vec::new();
    for def in reg.defs() {
        if !stored.profile.fields.contains_key(&def.key) {
            continue;
        }
        let token = make_token(pool, "field", &format!("{profile_id}|{}", def.key), chat_id).await?;
        rows.push(vec![button(def.label_for(loc), format!("pr:ef:{token}"))]);
    }
    rows.push(vec![button(loc.pick("Back to card", "بازگشت به کارت"), format!("pr:open:{profile_id}"))]);
    let text = match loc {
        Locale::En => "<b>Edit a field</b>\nPick the field to change.",
        Locale::Fa => "<b>ویرایش فیلد</b>\nفیلدی را که می‌خواهید تغییر دهید انتخاب کنید.",
    };
    Ok((text.to_string(), rows))
}

/// Ask one field. The staff editor keeps its own `pf:` callback namespace.
pub(crate) async fn ask_field(pool: &SqlitePool, token: &str, chat_id: i64, loc: Locale) -> Result<Vec<Reply>, String> {
    let Some(target) = resolve_token(pool, "field", token).await else { return Err(super::render::stale_button(loc)) };
    let Some((profile_id, field)) = target.split_once('|') else { return Err(super::render::stale_button(loc)) };
    let reg = MmRepository::registry(pool).await.map_err(|e| e.to_string())?;
    let Some(def) = reg.get(field).cloned() else { return Err(super::render::stale_button(loc)) };
    super::state::set_state(pool, chat_id, Some(&serde_json::json!({"flow": "profile_edit", "profile_id": profile_id, "field": field, "multi": []})))
        .await
        .map_err(|e| e.to_string())?;
    let reply = fields::ask_field_opts(chat_id, loc, &def, &[], false, None, false, &|d| format!("pf:{d}"));
    Ok(vec![super::render::with_edit_cancel(reply, loc)])
}

/// A `pf:` button: a choice, a bool, a multi-choice toggle, "done", "not applicable", or "skip".
pub(crate) async fn field_callback(pool: &SqlitePool, chat_id: i64, loc: Locale, action: &str, st: &serde_json::Value) -> Vec<Reply> {
    let profile_id = st.get("profile_id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let field = st.get("field").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let Ok(reg) = MmRepository::registry(pool).await else { return vec![Reply::text(chat_id, super::render::failed(loc, "registry"))] };
    let Some(def) = reg.get(&field).cloned() else {
        let _ = super::state::clear_state(pool, chat_id).await;
        return vec![super::render::stale_reply(chat_id, loc)];
    };
    if action == "skip" {
        let _ = super::state::clear_state(pool, chat_id).await;
        return card_reply(pool, &profile_id, chat_id, loc).await;
    }
    let mut selected: Vec<String> = st.get("multi").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    let value: Option<Value> = match (action.split_once(':'), &def.kind) {
        (Some(("c", i)), FieldKind::Choice(opts)) => i.parse::<usize>().ok().and_then(|i| opts.get(i)).map(|o| Value::Text(o.clone())),
        (Some(("b", v)), FieldKind::Bool) => Some(Value::Bool(v == "1")),
        (Some(("m", i)), FieldKind::MultiChoice(opts)) => {
            if let Some(opt) = i.parse::<usize>().ok().and_then(|i| opts.get(i)) {
                if let Some(pos) = selected.iter().position(|s| s == opt) {
                    selected.remove(pos);
                } else {
                    selected.push(opt.clone());
                }
                let _ = super::state::set_state(pool, chat_id, Some(&serde_json::json!({"flow": "profile_edit", "profile_id": profile_id, "field": field, "multi": selected}))).await;
                let reply = fields::ask_field_opts(chat_id, loc, &def, &selected, false, None, false, &|d| format!("pf:{d}"));
                return vec![super::render::with_edit_cancel(reply, loc)];
            }
            None
        }
        _ if action == "done" && matches!(def.kind, FieldKind::MultiChoice(_)) => {
            (!selected.is_empty()).then(|| Value::List(selected.clone()))
        }
        _ if action == "na" && matches!(def.kind, FieldKind::Text) => Some(Value::Text(fields::not_applicable_phrase(loc).to_string())),
        _ => None,
    };
    let Some(value) = value else {
        return vec![super::render::with_edit_cancel(Reply::text(chat_id, loc.pick("Use the buttons.", "از دکمه‌ها استفاده کنید.").to_string()), loc)];
    };
    save_value(pool, &profile_id, &field, value, chat_id, loc).await
}

/// Typed input while a field is open.
pub(crate) async fn field_text(pool: &SqlitePool, chat_id: i64, loc: Locale, st: &serde_json::Value, text: &str) -> Vec<Reply> {
    let profile_id = st.get("profile_id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let field = st.get("field").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let Ok(reg) = MmRepository::registry(pool).await else { return vec![Reply::text(chat_id, super::render::failed(loc, "registry"))] };
    let Some(def) = reg.get(&field).cloned() else {
        let _ = super::state::clear_state(pool, chat_id).await;
        return vec![super::render::stale_reply(chat_id, loc)];
    };
    let Some(value) = fields::parse_typed(&def, text) else {
        return vec![super::render::with_edit_cancel(
            fields::ask_field_opts(chat_id, loc, &def, &[], false, Some(loc.pick("I could not read that.", "نتوانستم این را بخوانم.").to_string()), false, &|d| format!("pf:{d}")),
            loc,
        )];
    };
    save_value(pool, &profile_id, &field, value, chat_id, loc).await
}

async fn save_value(pool: &SqlitePool, profile_id: &str, field: &str, value: Value, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let reg = match MmRepository::registry(pool).await {
        Ok(reg) => reg,
        Err(e) => return vec![Reply::text(chat_id, super::render::failed(loc, &e.to_string()))],
    };
    if let Err(e) = reg.validate_value_for(field, &value, loc) {
        return vec![Reply::text(chat_id, format!("{} {}", loc.pick("That does not look right:", "این درست به نظر نمی‌رسد:"), esc(&e)))];
    }
    let Some(mut stored) = MmRepository::get_profile(pool, profile_id).await.ok().flatten() else {
        return vec![super::render::stale_reply(chat_id, loc)];
    };
    if !stored.profile.set(field, value, Provenance::Matchmaker) {
        return vec![Reply::text(chat_id, loc.pick("That value could not be stored.", "آن مقدار ذخیره نشد.").to_string())];
    }
    if let Err(e) = MmRepository::update_profile_data(pool, &stored.profile).await {
        return vec![Reply::text(chat_id, super::render::failed(loc, &e.to_string()))];
    }
    MmRepository::audit_as_staff(pool, Actor::Operator, "staff_edit_field", "profile", profile_id, Some(field), chat_id).await;
    let _ = super::state::clear_state(pool, chat_id).await;
    card_reply(pool, profile_id, chat_id, loc).await
}

async fn card_reply(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    match super::oversight::card(pool, profile_id, chat_id, loc).await {
        Ok((text, keyboard)) => vec![Reply::with_keyboard(chat_id, text, keyboard)],
        Err(e) => vec![Reply::text(chat_id, e)],
    }
}

// ------------------------------------------------------------------ status actions

pub(crate) async fn set_status(pool: &SqlitePool, profile_id: &str, status: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    match MmRepository::set_status(pool, profile_id, status).await {
        Ok(_) => {
            MmRepository::audit_as_staff(pool, Actor::Operator, &format!("staff_{status}"), "profile", profile_id, None, chat_id).await;
            card_reply(pool, profile_id, chat_id, loc).await
        }
        Err(e) => vec![Reply::text(chat_id, super::render::failed(loc, &e.to_string()))],
    }
}

pub(crate) fn delete_confirm(profile_id: &str, loc: Locale) -> (String, Keyboard) {
    let text = match loc {
        Locale::En => "Delete this profile and everything attached to it? This cannot be undone.".to_string(),
        Locale::Fa => "این پروفایل و همهٔ داده‌های وابسته حذف شود؟ این کار برگشت‌پذیر نیست.".to_string(),
    };
    let keyboard = vec![
        vec![crate::telegram::types::danger(loc.pick("Delete profile", "حذف پروفایل"), format!("pr:delok:{profile_id}"))],
        vec![button(loc.pick("Cancel", "لغو"), format!("pr:open:{profile_id}"))],
    ];
    (text, keyboard)
}

pub(crate) async fn delete_profile(pool: &SqlitePool, ctx: &Ctx, profile_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    match crate::mm::erase::erase_profile(pool, &ctx.store, profile_id).await {
        Ok(n) if n > 0 => {
            MmRepository::audit_as_staff(pool, Actor::Operator, "staff_delete_profile", "profile", profile_id, None, chat_id).await;
            let (text, keyboard) = super::oversight::find_screen(pool, "", 0, chat_id, loc, None).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        Ok(_) => vec![super::render::stale_reply(chat_id, loc)],
        Err(e) => vec![Reply::text(chat_id, super::render::failed(loc, &e.to_string()))],
    }
}

// ------------------------------------------------------------------ photos

pub(crate) async fn photos(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    photos_page(pool, profile_id, chat_id, loc, 0).await
}

async fn photos_page(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale, requested: usize) -> Vec<Reply> {
    let rows = PhotoRepo::list(pool, profile_id).await.unwrap_or_default();
    let page = crate::telegram::home::Page::new(requested, rows.len());
    let mut text = match loc {
        Locale::En => format!("<b>Photos</b> ({})\n", rows.len()),
        Locale::Fa => format!("<b>عکس‌ها</b> ({})\n", rows.len()),
    };
    let mut keyboard: Keyboard = Vec::new();
    for row in rows.iter().skip(page.range().start).take(page.range().len()) {
        let token = match make_token(pool, "photo", &format!("{profile_id}|{}", row.id), chat_id).await {
            Ok(token) => token,
            Err(_) => continue,
        };
        text.push_str(&format!("• {} ({})\n", esc(row.original_name.as_deref().unwrap_or("photo")), esc(photo_status(loc, &row.status))));
        keyboard.push(vec![button(loc.pick("Delete photo", "حذف عکس"), format!("pr:phd:{token}"))]);
    }
    keyboard.extend(page.controls_with(loc, |page| format!("pr:ph:{profile_id}:{page}")));
    keyboard.push(vec![button(loc.pick("Add a photo", "افزودن عکس"), format!("pr:pha:{profile_id}"))]);
    keyboard.push(vec![button(loc.pick("Back to card", "بازگشت به کارت"), format!("pr:open:{profile_id}"))]);
    vec![Reply::with_keyboard(chat_id, text, keyboard)]
}

fn photo_status(loc: Locale, status: &str) -> &str {
    match status {
        "ready" => loc.pick("Ready", "آماده"),
        "pending" => loc.pick("Downloading", "در حال دریافت"),
        "failed" => loc.pick("Download failed", "دریافت ناموفق"),
        other => other,
    }
}

/// The add-photo prompt: the accepted types and limits, with «پایان» and Cancel so the flow is easy to leave.
fn photo_flow_prompt(chat_id: i64, loc: Locale, profile_id: &str, text: impl Into<String>) -> Reply {
    Reply::with_keyboard(
        chat_id,
        text,
        vec![
            vec![button(loc.pick("Done", "پایان"), format!("pr:phx:{profile_id}"))],
            vec![super::render::cancel_button(loc)],
        ],
    )
}

fn rejection_reason(loc: Locale, rejection: PhotoRejection) -> &'static str {
    match rejection {
        PhotoRejection::Duplicate => loc.pick("already on this profile", "از قبل روی این پروفایل است"),
        PhotoRejection::Limit => loc.pick("the profile already has 10 photos", "پروفایل از قبل ۱۰ عکس دارد"),
        PhotoRejection::TooLarge => loc.pick("larger than 10 MB", "بزرگ‌تر از ۱۰ مگابایت است"),
        PhotoRejection::NotImage => loc.pick("not a JPEG, PNG or WebP image", "JPEG، PNG یا WebP نیست"),
        PhotoRejection::Unreadable => loc.pick("the file could not be read", "فایل خوانده نشد"),
    }
}

pub(crate) async fn start_photo_add(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let _ = super::state::set_state(pool, chat_id, Some(&serde_json::json!({"flow": "profile_photo_add", "profile_id": profile_id}))).await;
    let text = loc.pick(
        "Send the photo you want to add. JPEG, PNG or WebP, up to 10 MB each; a profile can have 10 photos. Send several, then tap Done.",
        "عکسی را که می‌خواهید بیفزایید بفرستید. JPEG، PNG یا WebP، هر کدام تا ۱۰ مگابایت؛ هر پروفایل حداکثر ۱۰ عکس. چند عکس بفرستید و سپس «پایان» را بزنید.",
    );
    vec![photo_flow_prompt(chat_id, loc, profile_id, text)]
}

pub(crate) async fn delete_photo(pool: &SqlitePool, ctx: &Ctx, token: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let Some(target) = resolve_token(pool, "photo", token).await else { return vec![super::render::stale_reply(chat_id, loc)] };
    let Some((profile_id, photo_id)) = target.split_once('|') else { return vec![super::render::stale_reply(chat_id, loc)] };
    match PhotoRepo::delete(pool, profile_id, photo_id).await {
        Ok(Some(row)) => {
            if let Some(name) = &row.stored_name {
                let _ = ctx.store.remove(profile_id, name);
            }
            MmRepository::audit_as_staff(pool, Actor::Operator, "staff_delete_photo", "profile", profile_id, None, chat_id).await;
            photos(pool, profile_id, chat_id, loc).await
        }
        Ok(None) => vec![super::render::stale_reply(chat_id, loc)],
        Err(e) => vec![Reply::text(chat_id, super::render::failed(loc, &e.to_string()))],
    }
}

/// A photo forwarded while the "add photo" flow is open: download it with the staff bot and store the bytes.
pub(crate) async fn add_photo(pool: &SqlitePool, ctx: &Ctx, chat_id: i64, loc: Locale, st: &serde_json::Value, msg: &Message) -> Vec<Reply> {
    let profile_id = st.get("profile_id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let Some(file_id) = largest_photo(msg) else {
        let text = loc.pick("That is not a photo. Send a JPEG, PNG or WebP image.", "این عکس نیست. یک تصویر JPEG، PNG یا WebP بفرستید.");
        return vec![photo_flow_prompt(chat_id, loc, &profile_id, text)];
    };
    let Some(staff) = ctx.staff.as_ref() else { return vec![Reply::text(chat_id, super::render::failed(loc, "no staff bot"))] };
    let api = staff.api();
    let bytes = match api.get_file(&file_id).await {
        Ok(info) => match api.download_file(&info).await {
            Ok(bytes) => bytes,
            Err(e) => return vec![photo_flow_prompt(chat_id, loc, &profile_id, super::render::failed(loc, &e.to_string()))],
        },
        Err(e) => return vec![photo_flow_prompt(chat_id, loc, &profile_id, super::render::failed(loc, &e.to_string()))],
    };
    let outcome = match photo_repo::add_bytes(pool, &ctx.store, &profile_id, &[("staff-photo.jpg".to_string(), bytes)]).await {
        Ok(outcome) => outcome,
        Err(e) => return vec![photo_flow_prompt(chat_id, loc, &profile_id, super::render::failed(loc, &e))],
    };
    if outcome.photos.is_empty() {
        let reason = outcome
            .rejected
            .first()
            .map(|(_, rejection)| rejection_reason(loc, *rejection))
            .unwrap_or_else(|| loc.pick("the image could not be stored", "تصویر ذخیره نشد"));
        let text = match loc {
            Locale::En => format!("Photo not saved: {reason}. Send another or tap Cancel."),
            Locale::Fa => format!("عکس ذخیره نشد: {reason}. عکس دیگری بفرستید یا «لغو» را بزنید."),
        };
        return vec![photo_flow_prompt(chat_id, loc, &profile_id, text)];
    }
    MmRepository::audit_as_staff(pool, Actor::Operator, "staff_add_photo", "profile", &profile_id, None, chat_id).await;
    let count = PhotoRepo::count(pool, &profile_id).await.unwrap_or(0);
    let text = match loc {
        Locale::En => format!(
            "{} photo(s) added ({} of 10). Send another photo or tap Done.",
            outcome.photos.len(),
            count
        ),
        Locale::Fa => format!(
            "{} عکس افزوده شد ({} از ۱۰). عکس دیگری بفرستید یا «پایان» را بزنید.",
            outcome.photos.len(),
            count
        ),
    };
    vec![photo_flow_prompt(chat_id, loc, &profile_id, text)]
}

fn largest_photo(msg: &Message) -> Option<String> {
    if let Some(sizes) = &msg.photo {
        if let Some(largest) = sizes.iter().max_by_key(|p| p.file_size.unwrap_or(p.width * p.height)) {
            return Some(largest.file_id.clone());
        }
    }
    if let Some(doc) = &msg.document {
        if doc.mime_type.as_deref().map(|m| m.starts_with("image/")).unwrap_or(false) {
            return Some(doc.file_id.clone());
        }
    }
    None
}

// ------------------------------------------------------------------ preferences

pub(crate) async fn preferences(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    preferences_page(pool, profile_id, chat_id, loc, 0).await
}

async fn preferences_page(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale, requested: usize) -> Vec<Reply> {
    let prefs = MmRepository::get_preferences(pool, profile_id).await.unwrap_or_default();
    let page = crate::telegram::home::Page::new(requested, prefs.len());
    let reg = match MmRepository::registry(pool).await {
        Ok(reg) => reg,
        Err(e) => return vec![Reply::text(chat_id, super::render::failed(loc, &e.to_string()))],
    };
    let mut text = match loc {
        Locale::En => format!("<b>Preferences</b> ({})\n", prefs.len()),
        Locale::Fa => format!("<b>ترجیحات</b> ({})\n", prefs.len()),
    };
    let mut keyboard: Keyboard = Vec::new();
    for pref in prefs.iter().skip(page.range().start).take(page.range().len()) {
        text.push_str(&format!("• {}\n", esc(&describe_preference_for(pref, &reg, loc))));
        let token = match make_token(pool, "pref", &format!("{profile_id}|{}", pref.id), chat_id).await {
            Ok(token) => token,
            Err(_) => continue,
        };
        keyboard.push(vec![button(loc.pick("Remove preference", "حذف ترجیح"), format!("pr:prefd:{token}"))]);
    }
    keyboard.extend(page.controls_with(loc, |page| format!("pr:pref:{profile_id}:{page}")));
    keyboard.push(vec![button(loc.pick("Back to card", "بازگشت به کارت"), format!("pr:open:{profile_id}"))]);
    vec![Reply::with_keyboard(chat_id, text, keyboard)]
}

pub(crate) async fn delete_preference(pool: &SqlitePool, token: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let Some(target) = resolve_token(pool, "pref", token).await else { return vec![super::render::stale_reply(chat_id, loc)] };
    let Some((profile_id, pref_id)) = target.split_once('|') else { return vec![super::render::stale_reply(chat_id, loc)] };
    let mut prefs = MmRepository::get_preferences(pool, profile_id).await.unwrap_or_default();
    prefs.retain(|p| p.id != pref_id);
    if let Err(e) = MmRepository::save_preferences(pool, profile_id, &prefs).await {
        return vec![Reply::text(chat_id, super::render::failed(loc, &e.to_string()))];
    }
    MmRepository::audit_as_staff(pool, Actor::Operator, "staff_delete_preference", "profile", profile_id, None, chat_id).await;
    preferences(pool, profile_id, chat_id, loc).await
}

// ------------------------------------------------------------------ telegram link

pub(crate) async fn link_view(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let link = crate::telegram::repo::link_by_profile(pool, profile_id).await.ok().flatten();
    let mut text = match loc {
        Locale::En => "<b>Telegram link</b>\n".to_string(),
        Locale::Fa => "<b>اتصال تلگرام</b>\n".to_string(),
    };
    let mut keyboard: Keyboard = Vec::new();
    match link {
        Some(link) => {
            text.push_str(&format!(
                "{}: {}\n{}: {}\n",
                loc.pick("Chat", "گفتگو"),
                link.chat_id,
                loc.pick("Username", "نام کاربری"),
                esc(link.username.as_deref().unwrap_or("—"))
            ));
            keyboard.push(vec![button(loc.pick("Unlink", "قطع اتصال"), format!("pr:unlink:{profile_id}"))]);
        }
        None => {
            text.push_str(loc.pick("Not linked to a Telegram chat.", "به هیچ گفتگوی تلگرامی متصل نیست."));
            keyboard.push(vec![button(loc.pick("Create invite", "ایجاد دعوت‌نامه"), format!("pr:inv:{profile_id}"))]);
        }
    }
    keyboard.push(vec![button(loc.pick("Back to card", "بازگشت به کارت"), format!("pr:open:{profile_id}"))]);
    vec![Reply::with_keyboard(chat_id, text, keyboard)]
}

pub(crate) async fn unlink(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    match crate::telegram::repo::delete_link(pool, profile_id).await {
        Ok(()) => {
            MmRepository::audit_as_staff(pool, Actor::Operator, "staff_unlink", "profile", profile_id, None, chat_id).await;
            link_view(pool, profile_id, chat_id, loc).await
        }
        Err(e) => vec![Reply::text(chat_id, super::render::failed(loc, &e.to_string()))],
    }
}

/// The "Create invite" button on a profile card: a fresh invite, shown once in a message deleted after ten minutes.
pub(crate) async fn create_invite(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    super::inbox::invite_message(pool, profile_id, chat_id, loc).await
}

// ------------------------------------------------------------------ undo agent values

pub(crate) async fn undo_list(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    super::agent::undo_list(pool, profile_id, chat_id, loc).await
}

pub(crate) async fn undo_action(pool: &SqlitePool, action_id: i64, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let profile_id = match AutonomyRepo::get_action(pool, action_id).await {
        Ok(Some(action)) => action.profile_id,
        _ => return vec![super::render::stale_reply(chat_id, loc)],
    };
    match crate::mm::autonomy::undo_action(pool, action_id, Actor::Operator, loc).await {
        Ok(_) => {
            MmRepository::audit_as_staff(pool, Actor::Operator, "staff_undo_agent", "profile", &profile_id, None, chat_id).await;
            undo_list(pool, &profile_id, chat_id, loc).await
        }
        Err(e) => vec![Reply::text(chat_id, super::render::failed(loc, &e.to_string()))],
    }
}

// ------------------------------------------------------------------ intake note

pub(crate) async fn reveal_note(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    match IntakeRepo::note_for_profile(pool, profile_id).await {
        Ok(Some(note)) => {
            MmRepository::audit_as_staff(pool, Actor::Operator, "staff_reveal_note", "profile", profile_id, None, chat_id).await;
            vec![Reply::Ephemeral { chat_id, text: format!("<b>{}</b>\n{}", loc.pick("Intake note", "یادداشت ورودی"), esc(&note)), delete_after_secs: 600 }]
        }
        Ok(None) => vec![Reply::text(chat_id, loc.pick("No intake note for this profile.", "این پروفایل یادداشت ورودی ندارد.").to_string())],
        Err(e) => vec![Reply::text(chat_id, super::render::failed(loc, &e.to_string()))],
    }
}

// ------------------------------------------------------------------ leftover suggestions

pub(crate) async fn verify_leftover(pool: &SqlitePool, id: i64, chat_id: i64, loc: Locale) -> Vec<Reply> {
    match decide_suggestion_as(pool, Actor::Operator, id, SuggestionDecision::AcceptVerified, loc).await {
        Ok(()) => {
            MmRepository::audit_as_staff(pool, Actor::Operator, "staff_suggestion_verified", "suggestion", &id.to_string(), None, chat_id).await;
            let (text, keyboard) = super::oversight::leftover(pool, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        Err(e) => vec![Reply::text(chat_id, super::render::failed(loc, &e))],
    }
}

pub(crate) async fn start_leftover_edit(pool: &SqlitePool, id: i64, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let Ok(Some(sug)) = crate::ai::repo::get_suggestion(pool, id).await else {
        return vec![super::render::stale_reply(chat_id, loc)];
    };
    if sug.status != "pending" {
        return vec![super::render::stale_reply(chat_id, loc)];
    }
    let _ = super::state::set_state(pool, chat_id, Some(&serde_json::json!({"flow": "leftover_edit", "suggestion_id": id, "profile_id": sug.profile_id, "field": sug.field}))).await;
    let text = match loc {
        Locale::En => format!("Send the value to store for <b>{}</b>.", esc(&sug.field)),
        Locale::Fa => format!("مقدار ذخیره‌شدنی برای <b>{}</b> را بفرستید.", esc(&sug.field)),
    };
    vec![super::render::flow_prompt(chat_id, loc, text)]
}

pub(crate) async fn leftover_edit_text(pool: &SqlitePool, chat_id: i64, loc: Locale, st: &serde_json::Value, text: &str) -> Vec<Reply> {
    let id = st.get("suggestion_id").and_then(|v| v.as_i64()).unwrap_or(0);
    let profile_id = st.get("profile_id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let field = st.get("field").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let Ok(reg) = MmRepository::registry(pool).await else { return vec![Reply::text(chat_id, super::render::failed(loc, "registry"))] };
    let Some(def) = reg.get(&field).cloned() else { return vec![super::render::stale_reply(chat_id, loc)] };
    let Some(value) = fields::parse_typed(&def, text) else {
        return vec![Reply::text(chat_id, loc.pick("I could not read that.", "نتوانستم این را بخوانم.").to_string())];
    };
    if let Err(e) = reg.validate_value_for(&field, &value, loc) {
        return vec![Reply::text(chat_id, format!("{} {}", loc.pick("That does not look right:", "این درست به نظر نمی‌رسد:"), esc(&e)))];
    }
    let Some(mut stored) = MmRepository::get_profile(pool, &profile_id).await.ok().flatten() else {
        return vec![super::render::stale_reply(chat_id, loc)];
    };
    if !stored.profile.set(&field, value, Provenance::Matchmaker) {
        return vec![Reply::text(chat_id, loc.pick("That value could not be stored.", "آن مقدار ذخیره نشد.").to_string())];
    }
    if let Err(e) = MmRepository::update_profile_data(pool, &stored.profile).await {
        return vec![Reply::text(chat_id, super::render::failed(loc, &e.to_string()))];
    }
    let _ = crate::ai::repo::set_suggestion_status(pool, id, "accepted").await;
    MmRepository::audit_as_staff(pool, Actor::Operator, "staff_suggestion_edited", "suggestion", &id.to_string(), Some(&field), chat_id).await;
    let _ = super::state::clear_state(pool, chat_id).await;
    let (text, keyboard) = super::oversight::leftover(pool, loc).await;
    vec![Reply::with_keyboard(chat_id, text, keyboard)]
}

// ------------------------------------------------------------------ input dispatch

/// A typed message or a photo while a staff editor flow is open.
pub(crate) async fn handle_input(pool: &SqlitePool, ctx: &Ctx, chat_id: i64, loc: Locale, st: &serde_json::Value, msg: &Message) -> Vec<Reply> {
    let flow = st.get("flow").and_then(|v| v.as_str()).unwrap_or_default();
    match flow {
        "profile_edit" => match msg.text.as_deref() {
            Some(text) => field_text(pool, chat_id, loc, st, text).await,
            None => vec![super::render::flow_prompt(chat_id, loc, loc.pick("Send the value as text.", "مقدار را به‌صورت متن بفرستید."))],
        },
        "profile_photo_add" => add_photo(pool, ctx, chat_id, loc, st, msg).await,
        "batch_upload" => match msg.document {
            Some(_) => {
                let _ = super::state::clear_state(pool, chat_id).await;
                super::batch::handle(pool, ctx, chat_id, loc, msg).await
            }
            None => vec![super::render::flow_prompt(chat_id, loc, loc.pick("Send a .txt or .json file.", "یک فایل .txt یا .json بفرستید."))],
        },
        "leftover_edit" => match msg.text.as_deref() {
            Some(text) => leftover_edit_text(pool, chat_id, loc, st, text).await,
            None => vec![super::render::flow_prompt(chat_id, loc, loc.pick("Send the value as text.", "مقدار را به‌صورت متن بفرستید."))],
        },
        "match_reject" | "match_override" | "match_hold" | "match_note" => match msg.text.as_deref() {
            Some(text) => super::matches::handle_text(pool, chat_id, loc, st, text).await,
            None => vec![super::render::flow_prompt(chat_id, loc, loc.pick("Send the text.", "متن را بفرستید."))],
        },
        "inbox_reply" | "inbox_request_info" => match msg.text.as_deref() {
            Some(text) => super::inbox::handle_text(pool, chat_id, loc, st, text).await,
            None => vec![super::render::flow_prompt(chat_id, loc, loc.pick("Send the text.", "متن را بفرستید."))],
        },
        "adv_upload" => match msg.document {
            Some(_) => super::advanced::handle_document(pool, ctx, chat_id, loc, st, msg).await,
            None => vec![super::render::flow_prompt(chat_id, loc, loc.pick("Send a .json file.", "یک فایل .json بفرستید."))],
        },
        _ if super::settings::is_settings_flow(st) => match msg.text.as_deref() {
            Some(text) => match ctx.staff.as_ref() {
                Some(staff) => match super::settings::handle_text(pool, staff, ctx, chat_id, loc, st, msg, text).await {
                    Some(replies) => replies,
                    None => {
                        let _ = super::state::clear_state(pool, chat_id).await;
                        vec![Reply::text(chat_id, super::render::cancelled(loc))]
                    }
                },
                None => vec![super::render::stale_reply(chat_id, loc)],
            },
            None => vec![super::render::flow_prompt(chat_id, loc, loc.pick("Send the value as text.", "مقدار را به‌صورت متن بفرستید."))],
        },
        _ => {
            let _ = super::state::clear_state(pool, chat_id).await;
            vec![Reply::text(chat_id, super::render::cancelled(loc))]
        }
    }
}

/// A `pr:` callback that is not one of the read-only screens. Returns `None` when the action is unknown.
pub(crate) async fn callback(pool: &SqlitePool, ctx: &Ctx, chat_id: i64, loc: Locale, parts: &[&str]) -> Option<Vec<Reply>> {
    let replies = match parts {
        ["pr", "edit", profile_id] => match open_edit(pool, profile_id, chat_id, loc).await {
            Ok((text, keyboard)) => vec![Reply::with_keyboard(chat_id, text, keyboard)],
            Err(e) => vec![Reply::text(chat_id, e)],
        },
        ["pr", "ef", token] => match ask_field(pool, token, chat_id, loc).await {
            Ok(replies) => replies,
            Err(e) => vec![Reply::text(chat_id, e)],
        },
        ["pf", action] => {
            let st = super::state::get(pool, chat_id).await.ok().flatten().and_then(|s| s.state).unwrap_or(serde_json::Value::Null);
            field_callback(pool, chat_id, loc, action, &st).await
        }
        ["pr", "act", profile_id] => set_status(pool, profile_id, "active", chat_id, loc).await,
        ["pr", "arc", profile_id] => set_status(pool, profile_id, "archived", chat_id, loc).await,
        ["pr", "del", profile_id] => {
            let (text, keyboard) = delete_confirm(profile_id, loc);
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        ["pr", "delok", profile_id] => delete_profile(pool, ctx, profile_id, chat_id, loc).await,
        ["pr", "ph", profile_id] => photos(pool, profile_id, chat_id, loc).await,
        ["pr", "ph", profile_id, page] => photos_page(pool, profile_id, chat_id, loc, page.parse().ok()?).await,
        ["pr", "pha", profile_id] => start_photo_add(pool, profile_id, chat_id, loc).await,
        ["pr", "phx", profile_id] => {
            let _ = super::state::clear_state(pool, chat_id).await;
            photos(pool, profile_id, chat_id, loc).await
        }
        ["pr", "phd", token] => delete_photo(pool, ctx, token, chat_id, loc).await,
        ["pr", "pref", profile_id] => preferences(pool, profile_id, chat_id, loc).await,
        ["pr", "pref", profile_id, page] => preferences_page(pool, profile_id, chat_id, loc, page.parse().ok()?).await,
        ["pr", "prefd", token] => delete_preference(pool, token, chat_id, loc).await,
        ["pr", "link", profile_id] => link_view(pool, profile_id, chat_id, loc).await,
        ["pr", "unlink", profile_id] => unlink(pool, profile_id, chat_id, loc).await,
        ["pr", "inv", profile_id] => create_invite(pool, profile_id, chat_id, loc).await,
        ["pr", "undo", profile_id] => undo_list(pool, profile_id, chat_id, loc).await,
        ["pr", "undoa", id] => match id.parse::<i64>() {
            Ok(id) => undo_action(pool, id, chat_id, loc).await,
            Err(_) => vec![super::render::stale_reply(chat_id, loc)],
        },
        ["pr", "note", profile_id] => reveal_note(pool, profile_id, chat_id, loc).await,
        ["pr", "pv", profile_id] => {
            let ids: Vec<String> = PhotoRepo::list(pool, profile_id).await.unwrap_or_default().into_iter().map(|p| p.id).collect();
            if ids.is_empty() {
                vec![Reply::text(chat_id, loc.pick("No photos.", "عکسی نیست.").to_string())]
            } else {
                MmRepository::audit_as_staff(pool, Actor::Operator, "staff_photo_view", "profile", profile_id, None, chat_id).await;
                vec![Reply::SendPhotos { chat_id, profile_id: profile_id.to_string(), photo_ids: ids }]
            }
        }
        ["pr", "sugv", id] => match id.parse::<i64>() {
            Ok(id) => verify_leftover(pool, id, chat_id, loc).await,
            Err(_) => vec![super::render::stale_reply(chat_id, loc)],
        },
        ["pr", "suge", id] => match id.parse::<i64>() {
            Ok(id) => start_leftover_edit(pool, id, chat_id, loc).await,
            Err(_) => vec![super::render::stale_reply(chat_id, loc)],
        },
        _ => return None,
    };
    Some(replies)
}
