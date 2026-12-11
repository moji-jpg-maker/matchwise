//! Advanced configuration: list, download and upload rule sets, scoring configs, questionnaires and fields.
//!
//! A download is a JSON document in `{kind, id?, name, description?, scoring_config_id?, definition}` form; fields
//! are a plain array. An upload is parsed, validated with the same validators the save services use, held in a
//! `mm_staff_handles` row for 30 minutes, and only written when the operator confirms.

use chrono::Utc;
use matchmaking_core::autonomy::Actor;
use matchmaking_core::{validate_instrument_for, validate_ruleset_for, validate_scoring_config, FieldDef, Instrument, Locale, RuleSet, ScoringConfig};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::render::esc;
use crate::mm::repository::MmRepository;
use crate::telegram::types::{button, Keyboard, Message, Reply};

const MAX_UPLOAD_BYTES: usize = 1024 * 1024;
const UPLOAD_TTL_SECS: i64 = 30 * 60;

fn back(loc: Locale, target: &str) -> Vec<crate::telegram::types::InlineButton> {
    vec![button(super::render::back_label(loc), target.to_string())]
}

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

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

// ------------------------------------------------------------------ home

pub async fn screen(loc: Locale) -> (String, Keyboard) {
    let text = match loc {
        Locale::En => "<b>Advanced configuration</b>\nDownload or upload JSON.".to_string(),
        Locale::Fa => "<b>پیکربندی پیشرفته</b>\nJSON را بارگیری یا بارگذاری کنید.".to_string(),
    };
    let keyboard = vec![
        vec![button(loc.pick("Rule sets", "مجموعه‌قواعد"), "st:adv:rs"), button(loc.pick("Scoring configs", "پیکربندی امتیاز"), "st:adv:sc")],
        vec![button(loc.pick("Questionnaires", "پرسشنامه‌ها"), "st:adv:q"), button(loc.pick("Fields", "فیلدها"), "st:adv:f")],
        vec![button(loc.pick("Upload", "بارگذاری"), "st:adv:up")],
        back(loc, "st:home"),
    ];
    (text, keyboard)
}

// ------------------------------------------------------------------ rule sets

pub async fn rule_sets(pool: &SqlitePool, include_archived: bool, loc: Locale) -> (String, Keyboard) {
    let rows = crate::mm::rules_commands::list_rule_sets(pool, Some(include_archived)).await.unwrap_or_default();
    let mut text = match loc {
        Locale::En => format!("<b>Rule sets</b> ({})\n", rows.len()),
        Locale::Fa => format!("<b>مجموعه‌قواعد</b> ({})\n", rows.len()),
    };
    let mut keyboard: Keyboard = Vec::new();
    for row in &rows {
        text.push_str(&format!("• {} v{} ({} rules)\n", esc(&row.name), row.current_version, row.rule_count));
        keyboard.push(vec![
            button(loc.pick("Download", "بارگیری"), format!("st:adv:rsd:{}", row.id)),
            button(
                if row.archived { loc.pick("Restore", "بازگردانی") } else { loc.pick("Archive", "بایگانی") },
                format!("st:adv:rsa:{}:{}", row.id, if row.archived { 0 } else { 1 }),
            ),
        ]);
    }
    keyboard.push(vec![button(
        if include_archived { loc.pick("Hide archived", "پنهان‌کردن بایگانی") } else { loc.pick("Show archived", "نمایش بایگانی") },
        if include_archived { "st:adv:rs" } else { "st:adv:rs:1" },
    )]);
    keyboard.push(back(loc, "st:adv"));
    (text, keyboard)
}

pub async fn download_rule_set(pool: &SqlitePool, chat_id: i64, id: &str, loc: Locale) -> Vec<Reply> {
    match crate::mm::rules_commands::get_rule_set(pool, id, None).await {
        Ok(view) => {
            let doc = json!({
                "kind": "rule_set",
                "id": view.id,
                "name": view.name,
                "description": view.description,
                "scoring_config_id": view.scoring_config_id,
                "definition": view.definition,
            });
            let bytes = serde_json::to_vec_pretty(&doc).unwrap_or_default();
            vec![Reply::document(chat_id, bytes, format!("rule-set-{}.json", short(&view.id)), loc.pick("Rule set", "مجموعه‌قواعد").to_string())]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

// ------------------------------------------------------------------ scoring configs

pub async fn scoring_configs(pool: &SqlitePool, include_archived: bool, loc: Locale) -> (String, Keyboard) {
    let rows = crate::mm::scoring_config_commands::list_scoring_configs(pool, Some(include_archived)).await.unwrap_or_default();
    let mut text = match loc {
        Locale::En => format!("<b>Scoring configs</b> ({})\n", rows.len()),
        Locale::Fa => format!("<b>پیکربندی‌های امتیاز</b> ({})\n", rows.len()),
    };
    let mut keyboard: Keyboard = Vec::new();
    for row in &rows {
        text.push_str(&format!("• {} v{}\n", esc(&row.name), row.current_version));
        keyboard.push(vec![
            button(loc.pick("Download", "بارگیری"), format!("st:adv:scd:{}", row.id)),
            button(
                if row.archived { loc.pick("Restore", "بازگردانی") } else { loc.pick("Archive", "بایگانی") },
                format!("st:adv:sca:{}:{}", row.id, if row.archived { 0 } else { 1 }),
            ),
        ]);
    }
    keyboard.push(vec![button(
        if include_archived { loc.pick("Hide archived", "پنهان‌کردن بایگانی") } else { loc.pick("Show archived", "نمایش بایگانی") },
        if include_archived { "st:adv:sc" } else { "st:adv:sc:1" },
    )]);
    keyboard.push(back(loc, "st:adv"));
    (text, keyboard)
}

pub async fn download_scoring_config(pool: &SqlitePool, chat_id: i64, id: &str, loc: Locale) -> Vec<Reply> {
    match crate::mm::scoring_config_commands::get_scoring_config(pool, id, None).await {
        Ok(view) => {
            let doc = json!({
                "kind": "scoring_config",
                "id": view.id,
                "name": view.name,
                "description": view.description,
                "definition": view.definition,
            });
            let bytes = serde_json::to_vec_pretty(&doc).unwrap_or_default();
            vec![Reply::document(chat_id, bytes, format!("scoring-config-{}.json", short(&view.id)), loc.pick("Scoring config", "پیکربندی امتیاز").to_string())]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

// ------------------------------------------------------------------ instruments

pub async fn instruments(pool: &SqlitePool, include_archived: bool, loc: Locale) -> (String, Keyboard) {
    let rows = crate::questionnaires::commands::list_instruments(pool, Some(include_archived), Some(loc.code().to_string())).await.unwrap_or_default();
    let mut text = match loc {
        Locale::En => format!("<b>Questionnaires</b> ({})\n", rows.len()),
        Locale::Fa => format!("<b>پرسشنامه‌ها</b> ({})\n", rows.len()),
    };
    let mut keyboard: Keyboard = Vec::new();
    for row in &rows {
        text.push_str(&format!("• {} v{}\n", esc(&row.instrument.name), row.instrument.version));
        keyboard.push(vec![
            button(loc.pick("Download", "بارگیری"), format!("st:adv:qd:{}", row.instrument.key)),
            button(
                if row.archived { loc.pick("Restore", "بازگردانی") } else { loc.pick("Archive", "بایگانی") },
                format!("st:adv:qa:{}:{}", row.instrument.key, if row.archived { 0 } else { 1 }),
            ),
        ]);
    }
    keyboard.push(vec![button(
        if include_archived { loc.pick("Hide archived", "پنهان‌کردن بایگانی") } else { loc.pick("Show archived", "نمایش بایگانی") },
        if include_archived { "st:adv:q" } else { "st:adv:q:1" },
    )]);
    keyboard.push(back(loc, "st:adv"));
    (text, keyboard)
}

pub async fn download_instrument(pool: &SqlitePool, chat_id: i64, key: &str, loc: Locale) -> Vec<Reply> {
    match crate::questionnaires::repo::get_instrument(pool, key, None).await {
        Ok(Some(row)) => {
            let doc = json!({
                "kind": "instrument",
                "id": row.instrument.key,
                "name": row.instrument.name,
                "description": row.instrument.description,
                "definition": row.instrument,
            });
            let bytes = serde_json::to_vec_pretty(&doc).unwrap_or_default();
            vec![Reply::document(chat_id, bytes, format!("instrument-{}.json", short(key)), loc.pick("Questionnaire", "پرسشنامه").to_string())]
        }
        _ => vec![Reply::text(chat_id, super::render::stale_button(loc))],
    }
}

// ------------------------------------------------------------------ fields

pub async fn fields(pool: &SqlitePool, chat_id: i64, loc: Locale) -> Vec<Reply> {
    match crate::mm::commands::list_fields(pool).await {
        Ok(defs) => {
            let mut text = match loc {
                Locale::En => format!("<b>Fields</b> ({})\n", defs.len()),
                Locale::Fa => format!("<b>فیلدها</b> ({})\n", defs.len()),
            };
            for def in defs.iter().take(20) {
                text.push_str(&format!("• {} ({})\n", esc(def.label_for(loc)), esc(&def.key)));
            }
            vec![Reply::with_keyboard(chat_id, text, vec![
                vec![button(loc.pick("Download all", "بارگیری همه"), "st:adv:fd")],
                back(loc, "st:adv"),
            ])]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

pub async fn download_fields(pool: &SqlitePool, chat_id: i64, loc: Locale) -> Vec<Reply> {
    match crate::mm::commands::list_fields(pool).await {
        Ok(defs) => {
            let bytes = serde_json::to_vec_pretty(&defs).unwrap_or_default();
            vec![Reply::document(chat_id, bytes, "fields.json".to_string(), loc.pick("Fields", "فیلدها").to_string())]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

// ------------------------------------------------------------------ upload

pub fn upload_kinds(loc: Locale) -> Keyboard {
    vec![
        vec![button(loc.pick("Rule set", "مجموعه‌قواعد"), "st:adv:up:rs"), button(loc.pick("Scoring config", "پیکربندی امتیاز"), "st:adv:up:sc")],
        vec![button(loc.pick("Questionnaire", "پرسشنامه"), "st:adv:up:q"), button(loc.pick("Fields", "فیلدها"), "st:adv:up:f")],
        back(loc, "st:adv"),
    ]
}

#[derive(Debug, Deserialize)]
struct UploadDoc {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    scoring_config_id: Option<String>,
    definition: Value,
}

fn issue_text(issues: &[String]) -> String {
    issues.iter().take(5).cloned().collect::<Vec<_>>().join("; ")
}

/// Parse, validate and hold an upload. Nothing is written until the operator confirms.
pub async fn handle_document(
    pool: &SqlitePool,
    ctx: &crate::telegram::worker::Ctx,
    chat_id: i64,
    loc: Locale,
    st: &Value,
    msg: &Message,
) -> Vec<Reply> {
    let kind = st.get("kind").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let Some(document) = &msg.document else {
        return vec![Reply::text(chat_id, loc.pick("Send a .json file.", "یک فایل .json بفرستید.").to_string())];
    };
    if document.file_size.unwrap_or(0) > MAX_UPLOAD_BYTES as i64 {
        return vec![Reply::text(chat_id, loc.pick("The file is larger than 1 MB.", "فایل بزرگ‌تر از ۱ مگابایت است.").to_string())];
    }
    let Some(staff) = ctx.staff.as_ref() else {
        return vec![Reply::text(chat_id, loc.pick("Upload is unavailable here.", "بارگذاری اینجا در دسترس نیست.").to_string())];
    };
    let api = staff.api();
    let info = match api.get_file(&document.file_id).await {
        Ok(info) => info,
        Err(error) => return vec![Reply::text(chat_id, super::render::failed(loc, &error.to_string()))],
    };
    if info.file_size.unwrap_or(0) > MAX_UPLOAD_BYTES as i64 {
        return vec![Reply::text(chat_id, loc.pick("The file is larger than 1 MB.", "فایل بزرگ‌تر از ۱ مگابایت است.").to_string())];
    }
    let bytes = match api.download_file(&info).await {
        Ok(bytes) => bytes,
        Err(error) => return vec![Reply::text(chat_id, super::render::failed(loc, &error.to_string()))],
    };
    handle_bytes(pool, chat_id, loc, &kind, &bytes).await
}

/// The real upload path: bytes already downloaded by the caller.
pub async fn handle_bytes(pool: &SqlitePool, chat_id: i64, loc: Locale, kind: &str, bytes: &[u8]) -> Vec<Reply> {
    if bytes.len() > MAX_UPLOAD_BYTES {
        return vec![Reply::text(chat_id, loc.pick("The file is larger than 1 MB.", "فایل بزرگ‌تر از ۱ مگابایت است.").to_string())];
    }
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => return vec![Reply::text(chat_id, loc.pick("The file is not UTF-8.", "فایل UTF-8 نیست.").to_string())],
    };
    let reg = match MmRepository::registry(pool).await {
        Ok(reg) => reg,
        Err(error) => return vec![Reply::text(chat_id, super::render::failed(loc, &error.to_string()))],
    };
    let (name, summary, payload) = match kind {
        "rs" => {
            let doc: UploadDoc = match serde_json::from_str(text) {
                Ok(doc) => doc,
                Err(error) => return vec![Reply::text(chat_id, invalid(loc, &error.to_string()))],
            };
            let definition: RuleSet = match serde_json::from_value(doc.definition) {
                Ok(definition) => definition,
                Err(error) => return vec![Reply::text(chat_id, invalid(loc, &error.to_string()))],
            };
            let issues: Vec<String> = validate_ruleset_for(&definition, &reg, loc)
                .into_iter()
                .map(|issue| match &issue.rule_id {
                    Some(id) => format!("{id}: {}", issue.message),
                    None => issue.message.clone(),
                })
                .collect();
            if !issues.is_empty() {
                return vec![Reply::text(chat_id, invalid(loc, &issue_text(&issues)))];
            }
            let name = if doc.name.trim().is_empty() { definition.name.clone() } else { doc.name.clone() };
            let version = match &doc.id {
                Some(id) => crate::mm::rules_commands::get_rule_set(pool, id, None).await.ok().map(|v| v.current_version + 1),
                None => None,
            };
            let summary = version.map(|v| format!("new version {v}")).unwrap_or_else(|| "new".to_string());
            let payload = json!({"kind": "rs", "id": doc.id, "name": name, "description": doc.description, "scoring_config_id": doc.scoring_config_id, "definition": definition});
            (name, format!("{} rules, {summary}", definition.rules.len()), payload)
        }
        "sc" => {
            let doc: UploadDoc = match serde_json::from_str(text) {
                Ok(doc) => doc,
                Err(error) => return vec![Reply::text(chat_id, invalid(loc, &error.to_string()))],
            };
            let definition: ScoringConfig = match serde_json::from_value(doc.definition) {
                Ok(definition) => definition,
                Err(error) => return vec![Reply::text(chat_id, invalid(loc, &error.to_string()))],
            };
            let issues = validate_scoring_config(&definition);
            if !issues.is_empty() {
                return vec![Reply::text(chat_id, invalid(loc, &issue_text(&issues)))];
            }
            let version = match &doc.id {
                Some(id) => crate::mm::scoring_config_commands::get_scoring_config(pool, id, None).await.ok().map(|v| v.current_version + 1),
                None => None,
            };
            let summary = version.map(|v| format!("new version {v}")).unwrap_or_else(|| "new".to_string());
            let payload = json!({"kind": "sc", "id": doc.id, "name": doc.name, "description": doc.description, "definition": definition});
            (doc.name.clone(), summary, payload)
        }
        "q" => {
            let doc: UploadDoc = match serde_json::from_str(text) {
                Ok(doc) => doc,
                Err(error) => return vec![Reply::text(chat_id, invalid(loc, &error.to_string()))],
            };
            let definition: Instrument = match serde_json::from_value(doc.definition) {
                Ok(definition) => definition,
                Err(error) => return vec![Reply::text(chat_id, invalid(loc, &error.to_string()))],
            };
            let issues = validate_instrument_for(&definition, &reg, loc);
            if !issues.is_empty() {
                return vec![Reply::text(chat_id, invalid(loc, &issue_text(&issues)))];
            }
            let version = crate::questionnaires::repo::get_instrument(pool, &definition.key, None)
                .await
                .ok()
                .flatten()
                .map(|row| row.instrument.version + 1);
            let summary = version.map(|v| format!("new version {v}")).unwrap_or_else(|| "new".to_string());
            let items = definition.items.len();
            let name = if doc.name.trim().is_empty() { definition.name.clone() } else { doc.name.clone() };
            let payload = json!({"kind": "q", "name": definition.name, "definition": definition});
            (name, format!("{items} items, {summary}"), payload)
        }
        "f" => {
            let defs: Vec<FieldDef> = match serde_json::from_str(text) {
                Ok(defs) => defs,
                Err(error) => return vec![Reply::text(chat_id, invalid(loc, &error.to_string()))],
            };
            for def in &defs {
                if let Some(order) = builtin_field_order(pool, &def.key).await {
                    if order < 1000 {
                        return vec![Reply::text(chat_id, invalid(loc, &format!("{} is a built-in field", def.key)))];
                    }
                }
                if let Err(error) = validate_field(pool, def, loc).await {
                    return vec![Reply::text(chat_id, invalid(loc, &error))];
                }
            }
            let payload = json!({"kind": "f", "definitions": defs});
            ("fields".to_string(), format!("{} fields", defs.len()), payload)
        }
        _ => return vec![Reply::text(chat_id, super::render::stale_button(loc))],
    };
    let token = match make_token(pool, "upload", &payload.to_string(), chat_id).await {
        Ok(token) => token,
        Err(error) => return vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    };
    let text = match loc {
        Locale::En => format!("<b>{}</b>\n{}\nConfirm to save.", esc(&name), esc(&summary)),
        Locale::Fa => format!("<b>{}</b>\n{}\nبرای ذخیره تأیید کنید.", esc(&name), esc(&summary)),
    };
    let keyboard = vec![
        vec![button(loc.pick("Confirm", "تأیید"), format!("st:adv:upok:{token}")), button(loc.pick("Cancel", "لغو"), "st:adv")],
    ];
    vec![Reply::with_keyboard(chat_id, text, keyboard)]
}

fn invalid(loc: Locale, detail: &str) -> String {
    match loc {
        Locale::En => format!("Not saved. {}", esc(detail)),
        Locale::Fa => format!("ذخیره نشد. {}", esc(detail)),
    }
}

async fn builtin_field_order(pool: &SqlitePool, key: &str) -> Option<i64> {
    sqlx::query_scalar("SELECT sort_order FROM mm_field_definitions WHERE org_id = ? AND key = ?")
        .bind(crate::mm::repository::ORG)
        .bind(key)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
}

async fn validate_field(pool: &SqlitePool, def: &FieldDef, loc: Locale) -> Result<(), String> {
    crate::mm::commands::validate_field_def_for_staff(def, loc)?;
    let _ = pool;
    Ok(())
}

/// Confirm a held upload. An expired or missing handle saves nothing.
pub async fn confirm_upload(pool: &SqlitePool, chat_id: i64, token: &str, loc: Locale) -> Vec<Reply> {
    let row: Option<(String, String)> = sqlx::query_as("SELECT target_id, created_at FROM mm_staff_handles WHERE token=? AND kind='upload'")
        .bind(token)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    let Some((payload, created_at)) = row else {
        return vec![Reply::text(chat_id, super::render::stale_button(loc))];
    };
    let fresh = chrono::DateTime::parse_from_rfc3339(&created_at)
        .map(|at| Utc::now().signed_duration_since(at).num_seconds() <= UPLOAD_TTL_SECS)
        .unwrap_or(false);
    if !fresh {
        let _ = sqlx::query("DELETE FROM mm_staff_handles WHERE token=?").bind(token).execute(pool).await;
        return vec![Reply::text(chat_id, loc.pick("That upload expired; send it again.", "آن بارگذاری منقضی شد؛ دوباره بفرستید.").to_string())];
    }
    let value: Value = match serde_json::from_str(&payload) {
        Ok(value) => value,
        Err(_) => return vec![Reply::text(chat_id, super::render::stale_button(loc))],
    };
    let kind = value.get("kind").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let result = apply_upload(pool, &value, &kind, loc).await;
    match result {
        Ok(()) => {
            let _ = sqlx::query("DELETE FROM mm_staff_handles WHERE token=?").bind(token).execute(pool).await;
            MmRepository::audit_as_staff(pool, Actor::Operator, "staff_config_uploaded", "settings", "advanced", Some(&kind), chat_id).await;
            vec![Reply::text(chat_id, loc.pick("Saved.", "ذخیره شد.").to_string())]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

async fn apply_upload(pool: &SqlitePool, value: &Value, kind: &str, loc: Locale) -> Result<(), String> {
    match kind {
        "rs" => {
            let definition: RuleSet = serde_json::from_value(value["definition"].clone()).map_err(|e| e.to_string())?;
            let id = value.get("id").and_then(|v| v.as_str()).map(str::to_string);
            let name = value.get("name").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let description = value.get("description").and_then(|v| v.as_str()).map(str::to_string);
            let scoring = value.get("scoring_config_id").and_then(|v| v.as_str()).map(str::to_string);
            crate::mm::rules_commands::save_rule_set(pool, id, name, description, definition, scoring, None, Some(loc.code().to_string())).await.map(|_| ())
        }
        "sc" => {
            let definition: ScoringConfig = serde_json::from_value(value["definition"].clone()).map_err(|e| e.to_string())?;
            let id = value.get("id").and_then(|v| v.as_str()).map(str::to_string);
            let name = value.get("name").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let description = value.get("description").and_then(|v| v.as_str()).map(str::to_string);
            crate::mm::scoring_config_commands::save_scoring_config(pool, id, name, description, definition, None).await.map(|_| ())
        }
        "q" => {
            let instrument: Instrument = serde_json::from_value(value["definition"].clone()).map_err(|e| e.to_string())?;
            crate::questionnaires::commands::save_instrument(pool, instrument, Some(loc.code().to_string())).await.map(|_| ())
        }
        "f" => {
            let defs: Vec<FieldDef> = serde_json::from_value(value["definitions"].clone()).map_err(|e| e.to_string())?;
            for def in defs {
                crate::mm::commands::save_field(pool, def, Some(loc.code().to_string())).await?;
            }
            Ok(())
        }
        _ => Err("unknown upload kind".into()),
    }
}
