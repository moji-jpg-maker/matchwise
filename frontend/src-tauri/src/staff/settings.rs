//! Owner-only settings: AI provider/model/key, cloud consent, extraction presets, introduction sharing, registration,
//! the blocklist and the intake worker. A save writes a `mm_settings_overrides` row, rebuilds the effective
//! configuration, validates it and applies it. An invalid save is rolled back.

use matchmaking_core::autonomy::Actor;
use matchmaking_core::{FieldKind, Locale, NEVER_SHARED};
use serde_json::Value;
use sqlx::SqlitePool;

use super::render::esc;
use super::StaffRuntime;
use crate::mm::repository::MmRepository;
use crate::runtime::config::RuntimeConfig;
use crate::runtime::overrides;
use crate::telegram::types::{button, Keyboard, Message, Reply};

fn back(loc: Locale, target: &str) -> Vec<crate::telegram::types::InlineButton> {
    vec![button(super::render::back_label(loc), target.to_string())]
}

fn yes_no(loc: Locale, value: bool) -> String {
    if value {
        loc.pick("on", "روشن").to_string()
    } else {
        loc.pick("off", "خاموش").to_string()
    }
}

// ------------------------------------------------------------------ applying a save

async fn apply_effective(pool: &SqlitePool, staff: &StaffRuntime, chat_id: i64) -> Result<RuntimeConfig, String> {
    let Some(reload) = staff.reload() else { return Err("settings are not available".into()) };
    let file = crate::runtime::config::load(reload.config_path.as_deref(), &reload.env).config;
    let effective = overrides::effective(&file, pool).await?;
    let stored = crate::ai::settings::resolve_key(pool).await.ok().flatten().is_some();
    let errors: Vec<String> = effective
        .validate_with_key(&reload.env, stored)
        .into_iter()
        .filter(|issue| issue.is_error())
        .map(|issue| issue.message)
        .collect();
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    let level = effective.level()?;
    crate::runtime::provision::apply_config(pool, &effective, level).await?;
    let old = reload.config.lock().map(|c| c.clone()).unwrap_or_default();
    if let Ok(mut cell) = reload.config.lock() {
        *cell = effective.clone();
    }
    if old.intake != effective.intake {
        staff.restart_intake(&effective).await;
    }
    let _ = chat_id;
    Ok(effective)
}

/// Write one override and apply it. On failure the previous row is restored and the errors are returned.
pub async fn save_override(pool: &SqlitePool, staff: &StaffRuntime, chat_id: i64, key: &str, value: Value) -> Result<RuntimeConfig, String> {
    let previous: Option<String> = sqlx::query_scalar("SELECT value FROM mm_settings_overrides WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
    overrides::set(pool, key, &value, Some(chat_id)).await?;
    match apply_effective(pool, staff, chat_id).await {
        Ok(config) => {
            MmRepository::audit_as_staff(pool, Actor::Operator, "staff_setting_changed", "settings", key, None, chat_id).await;
            Ok(config)
        }
        Err(error) => {
            match previous {
                Some(raw) => {
                    if let Ok(value) = serde_json::from_str::<Value>(&raw) {
                        let _ = overrides::set(pool, key, &value, Some(chat_id)).await;
                    }
                }
                None => {
                    let _ = overrides::remove(pool, key).await;
                }
            }
            Err(error)
        }
    }
}

pub async fn reset_intake(pool: &SqlitePool, staff: &StaffRuntime, chat_id: i64) -> Result<RuntimeConfig, String> {
    overrides::remove_prefix(pool, "intake.").await?;
    let config = apply_effective(pool, staff, chat_id).await?;
    MmRepository::audit_as_staff(pool, Actor::Operator, "staff_setting_reset", "settings", "intake", None, chat_id).await;
    Ok(config)
}

async fn override_names(pool: &SqlitePool) -> Vec<String> {
    overrides::names(pool).await.unwrap_or_default()
}

fn source(names: &[String], key: &str) -> &'static str {
    if names.iter().any(|name| name == key) {
        "bot"
    } else {
        "file"
    }
}

// ------------------------------------------------------------------ settings home

pub async fn screen(pool: &SqlitePool, config: &RuntimeConfig, loc: Locale) -> (String, Keyboard) {
    let text = match loc {
        Locale::En => "<b>Settings</b>\nOwners only.".to_string(),
        Locale::Fa => "<b>تنظیمات</b>\nفقط مالکان.".to_string(),
    };
    let _ = config;
    let _ = pool;
    let keyboard = vec![
        vec![button("AI", "st:ai"), button(loc.pick("Consent", "رضایت"), "st:consent")],
        vec![button(loc.pick("Presets", "پیش‌تنظیم‌ها"), "st:presets"), button(loc.pick("Sharing", "اشتراک"), "st:sharing")],
        vec![button(loc.pick("Registration", "ثبت‌نام"), "st:reg"), button(loc.pick("Blocklist", "فهرست مسدود"), "st:block")],
        vec![button(loc.pick("Intake", "ورودی‌ها"), "st:intake"), button(loc.pick("Advanced config", "پیکربندی پیشرفته"), "st:adv")],
        vec![button(super::render::back_label(loc), "home:back")],
    ];
    (text, keyboard)
}

// ------------------------------------------------------------------ AI

pub async fn ai_screen(pool: &SqlitePool, config: &RuntimeConfig, loc: Locale) -> (String, Keyboard) {
    let key = crate::ai::settings::resolve_key(pool).await.ok().flatten();
    let (has_key, source) = match &key {
        Some((_, source)) => (true, *source),
        None => (false, "none"),
    };
    let text = match loc {
        Locale::En => format!(
            "<b>AI</b>\nProvider: {}\nModel: {}\nBase URL: {}\nKey: {} ({source})",
            esc(&config.ai.provider),
            esc(&config.ai.model),
            esc(&config.ai.base_url),
            if has_key { "set" } else { "missing" },
        ),
        Locale::Fa => format!(
            "<b>هوش مصنوعی</b>\nارائه‌دهنده: {}\nمدل: {}\nنشانی: {}\nکلید: {} ({source})",
            esc(&config.ai.provider),
            esc(&config.ai.model),
            esc(&config.ai.base_url),
            if has_key { "تنظیم‌شده" } else { "ناموجود" },
        ),
    };
    let keyboard = vec![
        vec![button(loc.pick("Provider", "ارائه‌دهنده"), "st:ai:prov"), button(loc.pick("Model", "مدل"), "st:ai:model")],
        vec![button(loc.pick("Base URL", "نشانی پایه"), "st:ai:url")],
        vec![button(loc.pick("Set API key", "تنظیم کلید API"), "st:ai:key"), button(loc.pick("Clear key", "پاک کردن کلید"), "st:ai:keyclear")],
        vec![button(loc.pick("Test connection", "آزمایش اتصال"), "st:ai:test")],
        back(loc, "st:home"),
    ];
    (text, keyboard)
}

pub fn provider_keyboard(loc: Locale) -> Keyboard {
    let mut rows: Keyboard = Vec::new();
    for provider in crate::ai::models::provider_catalog() {
        rows.push(vec![button(provider.label, format!("st:ai:setp:{}", provider.id))]);
    }
    rows.push(back(loc, "st:ai"));
    rows
}

pub fn model_keyboard(loc: Locale) -> Keyboard {
    let mut rows: Keyboard = Vec::new();
    for (index, model) in crate::ai::models::models().iter().enumerate() {
        rows.push(vec![button(model.label, format!("st:ai:setm:{index}"))]);
    }
    rows.push(vec![button(loc.pick("Type a model name", "نام مدل را تایپ کنید"), "st:ai:typem")]);
    rows.push(back(loc, "st:ai"));
    rows
}

pub async fn set_provider(pool: &SqlitePool, staff: &StaffRuntime, chat_id: i64, provider: &str, loc: Locale) -> Vec<Reply> {
    let provider = crate::ai::models::normalize_provider(provider);
    let base = crate::ai::settings::default_base_url(&provider);
    let result = async {
        save_override(pool, staff, chat_id, "ai.provider", Value::String(provider.clone())).await?;
        if !base.is_empty() {
            save_override(pool, staff, chat_id, "ai.base_url", Value::String(base.to_string())).await?;
        }
        Ok::<(), String>(())
    }
    .await;
    match result {
        Ok(()) => {
            let config = current_config(staff);
            let (text, keyboard) = ai_screen(pool, &config, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

pub async fn set_model(pool: &SqlitePool, staff: &StaffRuntime, chat_id: i64, model: &str, loc: Locale) -> Vec<Reply> {
    match save_override(pool, staff, chat_id, "ai.model", Value::String(model.trim().to_string())).await {
        Ok(config) => {
            let (text, keyboard) = ai_screen(pool, &config, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

pub fn current_config(staff: &StaffRuntime) -> RuntimeConfig {
    staff
        .reload()
        .and_then(|reload| reload.config.lock().ok().map(|c| c.clone()))
        .unwrap_or_default()
}

pub async fn test_connection(pool: &SqlitePool, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let key = crate::ai::settings::resolve_key(pool).await.ok().flatten().map(|(k, _)| k);
    match crate::ai::commands::test_connection(pool, Some(loc.code().to_string())).await {
        Ok(result) => {
            let text = match loc {
                Locale::En => format!("Connection ok (cloud: {}).", result.is_cloud),
                Locale::Fa => format!("اتصال برقرار است (ابری: {}).", result.is_cloud),
            };
            vec![Reply::text(chat_id, text)]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &redact_key(&error, key.as_deref())))],
    }
}

/// Replace any occurrence of the stored key in an error before it is shown, so a provider that echoes the key
/// cannot leak it back into the chat.
pub(crate) fn redact_key(error: &str, key: Option<&str>) -> String {
    match key {
        Some(key) if !key.is_empty() => error.replace(key, "•••"),
        _ => error.to_string(),
    }
}

// ------------------------------------------------------------------ consent

pub async fn consent_screen(pool: &SqlitePool, config: &RuntimeConfig, loc: Locale) -> (String, Keyboard) {
    let consent = crate::ai::settings::load_consent(pool).await.ok().flatten();
    let profiles: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_profiles WHERE org_id = ?")
        .bind(crate::mm::repository::ORG)
        .fetch_one(pool)
        .await
        .unwrap_or(0);
    let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_intake_queue WHERE org_id = ? AND status IN ('collecting','queued')")
        .bind(crate::mm::repository::ORG)
        .fetch_one(pool)
        .await
        .unwrap_or(0);
    let provider = esc(&config.ai.provider);
    let text = match loc {
        Locale::En => format!(
            "<b>Cloud consent</b>\nStatus: {}\nConfirming sends all {profiles} profiles and {queued} queued posts to {provider}.",
            if consent.is_some() { "given" } else { "not given" }
        ),
        Locale::Fa => format!(
            "<b>رضایت ابری</b>\nوضعیت: {}\nتأیید یعنی همهٔ {profiles} پروفایل و {queued} نوشتهٔ در صف به {provider} ارسال می‌شود.",
            if consent.is_some() { "داده‌شده" } else { "داده‌نشده" }
        ),
    };
    let mut keyboard = vec![
        vec![button(loc.pick("Confirm", "تأیید"), "st:consent:ok"), button(loc.pick("Cancel", "لغو"), "st:consent")],
    ];
    if consent.is_some() {
        keyboard.push(vec![button(loc.pick("Withdraw", "پس گرفتن"), "st:consent:no")]);
    }
    keyboard.push(back(loc, "st:home"));
    (text, keyboard)
}

pub async fn set_consent(pool: &SqlitePool, chat_id: i64, accept: bool, loc: Locale) -> Vec<Reply> {
    match crate::ai::commands::set_cloud_consent(pool, accept, false, Some(loc.code().to_string())).await {
        Ok(_) => {
            MmRepository::audit_as_staff(
                pool,
                Actor::Operator,
                if accept { "ai_cloud_consent_given" } else { "ai_cloud_consent_withdrawn" },
                "settings",
                "ai",
                Some(if accept { "without sensitive fields" } else { "withdrawn" }),
                chat_id,
            )
            .await;
            let config = current_config_from_pool(pool).await;
            let (text, keyboard) = consent_screen(pool, &config, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

async fn current_config_from_pool(pool: &SqlitePool) -> RuntimeConfig {
    let ai = crate::ai::settings::load_config(pool).await.unwrap_or_default();
    let mut config = RuntimeConfig::default();
    config.ai.provider = ai.provider;
    config.ai.model = ai.model;
    config.ai.base_url = ai.base_url;
    config
}

// ------------------------------------------------------------------ presets

pub async fn presets_screen(pool: &SqlitePool, loc: Locale) -> (String, Keyboard) {
    let view = crate::ai::commands::presets_view(pool, loc).await.ok();
    let mut text = match loc {
        Locale::En => "<b>Extraction presets</b>\n".to_string(),
        Locale::Fa => "<b>پیش‌تنظیم‌های استخراج</b>\n".to_string(),
    };
    let mut keyboard: Keyboard = Vec::new();
    if let Some(view) = &view {
        for preset in &view.presets {
            text.push_str(&format!("• {} ({} fields)\n", esc(&preset.name), preset.fields.len()));
            keyboard.push(vec![button(loc.pick("Delete", "حذف"), format!("st:preset:del:{}", preset.id))]);
        }
    }
    keyboard.push(vec![button(loc.pick("Create", "ساختن"), "st:preset:new")]);
    keyboard.push(back(loc, "st:home"));
    (text, keyboard)
}

pub async fn start_preset(pool: &SqlitePool, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let _ = super::state::set_state(pool, chat_id, Some(&serde_json::json!({"flow": "preset_name"}))).await;
    vec![super::render::flow_prompt(chat_id, loc, loc.pick("Send a name for the preset.", "یک نام برای پیش‌تنظیم بفرستید."))]
}

pub async fn preset_name_text(pool: &SqlitePool, chat_id: i64, loc: Locale, text: &str) -> Vec<Reply> {
    let name = text.trim().to_string();
    if name.is_empty() {
        return vec![Reply::text(chat_id, loc.pick("A preset needs a name.", "پیش‌تنظیم به نام نیاز دارد.").to_string())];
    }
    let _ = super::state::set_state(pool, chat_id, Some(&serde_json::json!({"flow": "preset_fields", "name": name, "selected": []}))).await;
    preset_fields_view(pool, chat_id, loc).await
}

async fn preset_fields_view(pool: &SqlitePool, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let st = super::state::get(pool, chat_id).await.ok().flatten().and_then(|s| s.state).unwrap_or(Value::Null);
    let selected: Vec<String> = st.get("selected").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    let view = match crate::ai::commands::presets_view(pool, loc).await {
        Ok(view) => view,
        Err(error) => return vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    };
    let mut text = match loc {
        Locale::En => format!("<b>Pick fields</b> ({})\n", selected.len()),
        Locale::Fa => format!("<b>فیلدها را انتخاب کنید</b> ({})\n", selected.len()),
    };
    let mut keyboard: Keyboard = Vec::new();
    for (index, field) in view.fields.iter().enumerate() {
        let mark = if selected.contains(&field.key) { "✓ " } else { "" };
        text.push_str(&format!("{mark}{}\n", esc(&field.label)));
        keyboard.push(vec![button(format!("{mark}{}", field.label), format!("st:pf:{index}"))]);
    }
    keyboard.push(vec![button(loc.pick("Done", "تمام"), "st:pf:done")]);
    vec![Reply::with_keyboard(chat_id, text, keyboard)]
}

pub async fn toggle_preset_field(pool: &SqlitePool, chat_id: i64, loc: Locale, index: usize) -> Vec<Reply> {
    let view = match crate::ai::commands::presets_view(pool, loc).await {
        Ok(view) => view,
        Err(error) => return vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    };
    let Some(field) = view.fields.get(index) else {
        return vec![Reply::text(chat_id, super::render::stale_button(loc))];
    };
    let mut st = super::state::get(pool, chat_id).await.ok().flatten().and_then(|s| s.state).unwrap_or(Value::Null);
    let mut selected: Vec<String> = st.get("selected").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    if let Some(pos) = selected.iter().position(|key| key == &field.key) {
        selected.remove(pos);
    } else {
        selected.push(field.key.clone());
    }
    if let Some(object) = st.as_object_mut() {
        object.insert("selected".into(), serde_json::json!(selected));
    }
    let _ = super::state::set_state(pool, chat_id, Some(&st)).await;
    preset_fields_view(pool, chat_id, loc).await
}

pub async fn finish_preset(pool: &SqlitePool, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let st = super::state::get(pool, chat_id).await.ok().flatten().and_then(|s| s.state).unwrap_or(Value::Null);
    let name = st.get("name").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let selected: Vec<String> = st.get("selected").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    if selected.is_empty() {
        return vec![Reply::text(chat_id, loc.pick("Choose at least one field.", "دست‌کم یک فیلد انتخاب کنید.").to_string())];
    }
    let _ = super::state::clear_state(pool, chat_id).await;
    match crate::ai::repo::save_extraction_preset(pool, None, &name, &selected, false, false).await {
        Ok(_) => {
            MmRepository::audit_as_staff(pool, Actor::Operator, "staff_preset_saved", "settings", "extraction", Some(&format!("{} fields", selected.len())), chat_id).await;
            let (text, keyboard) = presets_screen(pool, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error.to_string()))],
    }
}

pub async fn delete_preset(pool: &SqlitePool, chat_id: i64, id: &str, loc: Locale) -> Vec<Reply> {
    match crate::ai::repo::delete_extraction_preset(pool, id).await {
        Ok(()) => {
            MmRepository::audit_as_staff(pool, Actor::Operator, "staff_preset_deleted", "settings", "extraction", None, chat_id).await;
            let (text, keyboard) = presets_screen(pool, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error.to_string()))],
    }
}

// ------------------------------------------------------------------ sharing

async fn shareable_fields(pool: &SqlitePool) -> Vec<(String, String)> {
    let Ok(reg) = MmRepository::registry(pool).await else { return vec![] };
    reg.defs()
        .filter(|def| !NEVER_SHARED.contains(&def.key.as_str()) && !matches!(def.kind, FieldKind::Records(_)))
        .map(|def| (def.key.clone(), def.label.clone()))
        .collect()
}

pub async fn sharing_screen(pool: &SqlitePool, loc: Locale) -> (String, Keyboard) {
    let current = crate::telegram::repo::introduction_fields(pool).await.unwrap_or_default();
    let show_first = crate::telegram::repo::show_first_name(pool).await.unwrap_or(true);
    let fields = shareable_fields(pool).await;
    let mut text = match loc {
        Locale::En => format!("<b>Introduction sharing</b>\nFirst name: {}\n", yes_no(loc, show_first)),
        Locale::Fa => format!("<b>اشتراک معرفی</b>\nنام کوچک: {}\n", yes_no(loc, show_first)),
    };
    let mut keyboard: Keyboard = Vec::new();
    for (index, (key, label)) in fields.iter().enumerate() {
        let mark = if current.contains(key) { "✓ " } else { "" };
        text.push_str(&format!("{mark}{}\n", esc(label)));
        keyboard.push(vec![button(format!("{mark}{label}"), format!("st:share:{index}"))]);
    }
    keyboard.push(vec![button(loc.pick("Toggle first name", "تغییر نام کوچک"), "st:share:name")]);
    keyboard.push(back(loc, "st:home"));
    (text, keyboard)
}

pub async fn toggle_sharing(pool: &SqlitePool, chat_id: i64, index: usize, loc: Locale) -> Vec<Reply> {
    let fields = shareable_fields(pool).await;
    let Some((key, _)) = fields.get(index) else {
        return vec![Reply::text(chat_id, super::render::stale_button(loc))];
    };
    let mut current = crate::telegram::repo::introduction_fields(pool).await.unwrap_or_default();
    if let Some(pos) = current.iter().position(|f| f == key) {
        current.remove(pos);
    } else {
        current.push(key.clone());
    }
    let show_first = crate::telegram::repo::show_first_name(pool).await.unwrap_or(true);
    if let Err(error) = crate::telegram::repo::set_sharing(pool, &current, show_first).await {
        return vec![Reply::text(chat_id, super::render::failed(loc, &error.to_string()))];
    }
    MmRepository::audit_as_staff(pool, Actor::Operator, "staff_sharing_changed", "settings", "telegram", Some(&format!("{} fields", current.len())), chat_id).await;
    let (text, keyboard) = sharing_screen(pool, loc).await;
    vec![Reply::with_keyboard(chat_id, text, keyboard)]
}

pub async fn toggle_first_name(pool: &SqlitePool, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let current = crate::telegram::repo::introduction_fields(pool).await.unwrap_or_default();
    let show = !crate::telegram::repo::show_first_name(pool).await.unwrap_or(true);
    if let Err(error) = crate::telegram::repo::set_sharing(pool, &current, show).await {
        return vec![Reply::text(chat_id, super::render::failed(loc, &error.to_string()))];
    }
    MmRepository::audit_as_staff(pool, Actor::Operator, "staff_sharing_changed", "settings", "telegram", Some("first_name"), chat_id).await;
    let (text, keyboard) = sharing_screen(pool, loc).await;
    vec![Reply::with_keyboard(chat_id, text, keyboard)]
}

// ------------------------------------------------------------------ registration

pub async fn registration_screen(pool: &SqlitePool, config: &RuntimeConfig, loc: Locale) -> (String, Keyboard) {
    let open = crate::telegram::registration::configured_open(pool).await.unwrap_or(false);
    let names = override_names(pool).await;
    let text = match loc {
        Locale::En => format!(
            "<b>Registration</b>\nOpen: {} ({})\nDaily cap: {} ({})",
            yes_no(loc, open),
            source(&names, "telegram.open_registration"),
            config.telegram.max_registrations_per_day,
            source(&names, "telegram.max_registrations_per_day"),
        ),
        Locale::Fa => format!(
            "<b>ثبت‌نام</b>\nباز: {} ({})\nسقف روزانه: {} ({})",
            yes_no(loc, open),
            source(&names, "telegram.open_registration"),
            config.telegram.max_registrations_per_day,
            source(&names, "telegram.max_registrations_per_day"),
        ),
    };
    let keyboard = vec![
        vec![button(loc.pick("Open", "باز"), "st:reg:open"), button(loc.pick("Close", "بسته"), "st:reg:close")],
        vec![button(loc.pick("Daily cap", "سقف روزانه"), "st:reg:cap")],
        back(loc, "st:home"),
    ];
    (text, keyboard)
}

pub async fn set_registration(pool: &SqlitePool, staff: &StaffRuntime, chat_id: i64, open: bool, loc: Locale) -> Vec<Reply> {
    match save_override(pool, staff, chat_id, "telegram.open_registration", Value::Bool(open)).await {
        Ok(config) => {
            let (text, keyboard) = registration_screen(pool, &config, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

// ------------------------------------------------------------------ blocklist

pub async fn blocklist_screen(pool: &SqlitePool, loc: Locale) -> (String, Keyboard) {
    let chats = crate::telegram::registration::blocked_chats(pool).await.unwrap_or_default();
    let mut text = match loc {
        Locale::En => format!("<b>Blocklist</b> ({})\n", chats.len()),
        Locale::Fa => format!("<b>فهرست مسدود</b> ({})\n", chats.len()),
    };
    let mut keyboard: Keyboard = Vec::new();
    for chat in &chats {
        text.push_str(&format!("• {chat}\n"));
        keyboard.push(vec![button(loc.pick("Unblock", "رفع مسدودی"), format!("st:block:un:{chat}"))]);
    }
    keyboard.push(vec![button(loc.pick("Add by chat id", "افزودن با شناسه"), "st:block:add")]);
    keyboard.push(back(loc, "st:home"));
    (text, keyboard)
}

pub async fn unblock(pool: &SqlitePool, chat_id: i64, target: i64, loc: Locale) -> Vec<Reply> {
    match crate::telegram::registration::unblock_chat(pool, target).await {
        Ok(()) => {
            MmRepository::audit_as_staff(pool, Actor::Operator, "staff_blocklist_removed", "settings", "telegram", None, chat_id).await;
            let (text, keyboard) = blocklist_screen(pool, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

pub async fn add_block(pool: &SqlitePool, chat_id: i64, target: i64, loc: Locale) -> Vec<Reply> {
    match crate::telegram::registration::block_chat(pool, target).await {
        Ok(()) => {
            MmRepository::audit_as_staff(pool, Actor::Operator, "staff_blocklist_added", "settings", "telegram", None, chat_id).await;
            let (text, keyboard) = blocklist_screen(pool, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

// ------------------------------------------------------------------ intake

pub async fn intake_screen(pool: &SqlitePool, config: &RuntimeConfig, loc: Locale) -> (String, Keyboard) {
    let names = override_names(pool).await;
    let channels = config.intake.channels.iter().map(|id| id.to_string()).collect::<Vec<_>>().join(",");
    let text = match loc {
        Locale::En => format!(
            "<b>Intake</b>\nEnabled: {} ({})\nChannels: {} ({})\nBudget: {} ({})\nConcurrency: {} ({})\nAttempts: {} ({})\nBundle window: {}s ({})\nQuiet: {}s ({})",
            yes_no(loc, config.intake.enabled), source(&names, "intake.enabled"),
            esc(&channels), source(&names, "intake.channels"),
            config.intake.model_calls_per_day, source(&names, "intake.model_calls_per_day"),
            config.intake.concurrency, source(&names, "intake.concurrency"),
            config.intake.max_attempts, source(&names, "intake.max_attempts"),
            config.intake.bundle_window_secs, source(&names, "intake.bundle_window_secs"),
            config.intake.quiet_secs, source(&names, "intake.quiet_secs"),
        ),
        Locale::Fa => format!(
            "<b>ورودی‌ها</b>\nفعال: {} ({})\nکانال‌ها: {} ({})\nبودجه: {} ({})\nهم‌زمانی: {} ({})\nتلاش‌ها: {} ({})\nپنجرهٔ بسته: {}ث ({})\nسکوت: {}ث ({})",
            yes_no(loc, config.intake.enabled), source(&names, "intake.enabled"),
            esc(&channels), source(&names, "intake.channels"),
            config.intake.model_calls_per_day, source(&names, "intake.model_calls_per_day"),
            config.intake.concurrency, source(&names, "intake.concurrency"),
            config.intake.max_attempts, source(&names, "intake.max_attempts"),
            config.intake.bundle_window_secs, source(&names, "intake.bundle_window_secs"),
            config.intake.quiet_secs, source(&names, "intake.quiet_secs"),
        ),
    };
    let keyboard = vec![
        vec![button(loc.pick("Toggle enabled", "تغییر فعال"), "st:intake:toggle")],
        vec![button(loc.pick("Channels", "کانال‌ها"), "st:intake:channels"), button(loc.pick("Budget", "بودجه"), "st:intake:model_calls_per_day")],
        vec![button(loc.pick("Concurrency", "هم‌زمانی"), "st:intake:concurrency"), button(loc.pick("Attempts", "تلاش‌ها"), "st:intake:max_attempts")],
        vec![button(loc.pick("Bundle window", "پنجرهٔ بسته"), "st:intake:bundle_window_secs"), button(loc.pick("Quiet", "سکوت"), "st:intake:quiet_secs")],
        vec![button(loc.pick("Reset to file", "بازگشت به فایل"), "st:intake:reset")],
        back(loc, "st:home"),
    ];
    (text, keyboard)
}

pub async fn toggle_intake(pool: &SqlitePool, staff: &StaffRuntime, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let config = current_config(staff);
    match save_override(pool, staff, chat_id, "intake.enabled", Value::Bool(!config.intake.enabled)).await {
        Ok(config) => {
            let (text, keyboard) = intake_screen(pool, &config, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

/// Parse and save one intake setting from typed text.
pub async fn intake_edit(pool: &SqlitePool, staff: &StaffRuntime, chat_id: i64, key: &str, text: &str, loc: Locale) -> Vec<Reply> {
    let full = format!("intake.{key}");
    let value = match key {
        "channels" => {
            let mut ids = Vec::new();
            for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                match part.parse::<i64>() {
                    Ok(id) => ids.push(id),
                    Err(_) => return vec![Reply::text(chat_id, loc.pick("Channels must be comma-separated numeric ids.", "کانال‌ها باید شناسه‌های عددی جداشده با ویرگول باشند.").to_string())],
                }
            }
            serde_json::json!(ids)
        }
        "concurrency" => match text.trim().parse::<usize>() {
            Ok(n) => serde_json::json!(n),
            Err(_) => return vec![Reply::text(chat_id, loc.pick("Enter a number.", "یک عدد وارد کنید.").to_string())],
        },
        "model_calls_per_day" => match text.trim().parse::<u32>() {
            Ok(n) => serde_json::json!(n),
            Err(_) => return vec![Reply::text(chat_id, loc.pick("Enter a number.", "یک عدد وارد کنید.").to_string())],
        },
        "max_attempts" => match text.trim().parse::<i64>() {
            Ok(n) => serde_json::json!(n),
            Err(_) => return vec![Reply::text(chat_id, loc.pick("Enter a number.", "یک عدد وارد کنید.").to_string())],
        },
        "bundle_window_secs" => match text.trim().parse::<i64>() {
            Ok(n) => serde_json::json!(n),
            Err(_) => return vec![Reply::text(chat_id, loc.pick("Enter a number.", "یک عدد وارد کنید.").to_string())],
        },
        "quiet_secs" => match text.trim().parse::<i64>() {
            Ok(n) => serde_json::json!(n),
            Err(_) => return vec![Reply::text(chat_id, loc.pick("Enter a number.", "یک عدد وارد کنید.").to_string())],
        },
        _ => return vec![Reply::text(chat_id, super::render::stale_button(loc))],
    };
    match save_override(pool, staff, chat_id, &full, value).await {
        Ok(config) => {
            let (body, keyboard) = intake_screen(pool, &config, loc).await;
            vec![Reply::with_keyboard(chat_id, body, keyboard)]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

pub async fn reset_intake_screen(pool: &SqlitePool, staff: &StaffRuntime, chat_id: i64, loc: Locale) -> Vec<Reply> {
    match reset_intake(pool, staff, chat_id).await {
        Ok(config) => {
            let (text, keyboard) = intake_screen(pool, &config, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

// ------------------------------------------------------------------ typed flows

/// Handle a typed message for a settings flow. Returns `None` when the flow is not ours.
pub async fn handle_text(
    pool: &SqlitePool,
    staff: &StaffRuntime,
    ctx: &crate::telegram::worker::Ctx,
    chat_id: i64,
    loc: Locale,
    st: &Value,
    msg: &Message,
    text: &str,
) -> Option<Vec<Reply>> {
    let flow = st.get("flow").and_then(|v| v.as_str()).unwrap_or_default();
    let replies = match flow {
        "set_api_key" => {
            // Delete the message carrying the key first, before any validation or reply.
            if let Some(api) = ctx.staff.as_ref() {
                let _ = api.api().delete_message(chat_id, msg.message_id).await;
            }
            let _ = super::state::clear_state(pool, chat_id).await;
            let key = text.trim().to_string();
            if !crate::ai::commands::valid_key_shape(&key) {
                vec![Reply::text(chat_id, loc.pick("That does not look like an API key.", "این شبیه یک کلید API نیست.").to_string())]
            } else {
                match crate::ai::settings::store_db_key(pool, &key).await {
                    Ok(()) => {
                        MmRepository::audit_as_staff(pool, Actor::Operator, "ai_key_saved", "settings", "ai", None, chat_id).await;
                        vec![Reply::text(chat_id, loc.pick("Key saved.", "کلید ذخیره شد.").to_string())]
                    }
                    Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
                }
            }
        }
        "ai_base_url" => {
            let _ = super::state::clear_state(pool, chat_id).await;
            match save_override(pool, staff, chat_id, "ai.base_url", Value::String(text.trim().to_string())).await {
                Ok(config) => {
                    let (body, keyboard) = ai_screen(pool, &config, loc).await;
                    vec![Reply::with_keyboard(chat_id, body, keyboard)]
                }
                Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
            }
        }
        "ai_model" => {
            let _ = super::state::clear_state(pool, chat_id).await;
            set_model(pool, staff, chat_id, text, loc).await
        }
        "budget_edit" => {
            let key = st.get("key").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let _ = super::state::clear_state(pool, chat_id).await;
            let value = if key.ends_with("daily_spend_cap_usd") {
                match text.trim().parse::<f64>() {
                    Ok(n) => serde_json::json!(n),
                    Err(_) => return Some(vec![Reply::text(chat_id, loc.pick("Enter a number.", "یک عدد وارد کنید.").to_string())]),
                }
            } else {
                match text.trim().parse::<u32>() {
                    Ok(n) => serde_json::json!(n),
                    Err(_) => return Some(vec![Reply::text(chat_id, loc.pick("Enter a number.", "یک عدد وارد کنید.").to_string())]),
                }
            };
            match save_override(pool, staff, chat_id, &format!("autonomy.{}", key.trim_start_matches("autonomy.")), value).await {
                Ok(config) => {
                    let (body, keyboard) = super::agent::budgets(&config, loc);
                    vec![Reply::with_keyboard(chat_id, body, keyboard)]
                }
                Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
            }
        }
        "reg_cap" => {
            let _ = super::state::clear_state(pool, chat_id).await;
            match text.trim().parse::<u32>() {
                Ok(n) => match save_override(pool, staff, chat_id, "telegram.max_registrations_per_day", serde_json::json!(n)).await {
                    Ok(config) => {
                        let (body, keyboard) = registration_screen(pool, &config, loc).await;
                        vec![Reply::with_keyboard(chat_id, body, keyboard)]
                    }
                    Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
                },
                Err(_) => vec![Reply::text(chat_id, loc.pick("Enter a number.", "یک عدد وارد کنید.").to_string())],
            }
        }
        "block_add" => {
            let _ = super::state::clear_state(pool, chat_id).await;
            match text.trim().parse::<i64>() {
                Ok(id) => add_block(pool, chat_id, id, loc).await,
                Err(_) => vec![Reply::text(chat_id, loc.pick("Enter a numeric chat id.", "یک شناسهٔ عددی گفتگو وارد کنید.").to_string())],
            }
        }
        "intake_edit" => {
            let key = st.get("key").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let _ = super::state::clear_state(pool, chat_id).await;
            intake_edit(pool, staff, chat_id, &key, text, loc).await
        }
        "preset_name" => preset_name_text(pool, chat_id, loc, text).await,
        _ => return None,
    };
    Some(replies)
}

/// Handle a `st:` callback. Returns `None` when the action is unknown.
pub async fn handle_callback(
    pool: &SqlitePool,
    staff: &StaffRuntime,
    chat_id: i64,
    loc: Locale,
    parts: &[&str],
) -> Option<Vec<Reply>> {
    let config = current_config(staff);
    let replies = match parts {
        ["st", "home"] => {
            let (text, keyboard) = screen(pool, &config, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        ["st", "ai"] => {
            let (text, keyboard) = ai_screen(pool, &config, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        ["st", "ai", "prov"] => {
            let text = loc.pick("Choose a provider.", "یک ارائه‌دهنده انتخاب کنید.").to_string();
            vec![Reply::with_keyboard(chat_id, text, provider_keyboard(loc))]
        }
        ["st", "ai", "setp", provider] => set_provider(pool, staff, chat_id, provider, loc).await,
        ["st", "ai", "model"] => {
            let text = loc.pick("Choose a model, or type one.", "یک مدل انتخاب کنید یا تایپ کنید.").to_string();
            vec![Reply::with_keyboard(chat_id, text, model_keyboard(loc))]
        }
        ["st", "ai", "setm", index] => {
            let index = index.parse::<usize>().ok();
            match index.and_then(|i| crate::ai::models::models().get(i)) {
                Some(model) => set_model(pool, staff, chat_id, model.id, loc).await,
                None => vec![Reply::text(chat_id, super::render::stale_button(loc))],
            }
        }
        ["st", "ai", "typem"] => {
            let _ = super::state::set_state(pool, chat_id, Some(&serde_json::json!({"flow": "ai_model"}))).await;
            vec![super::render::flow_prompt(chat_id, loc, loc.pick("Send the model name.", "نام مدل را بفرستید."))]
        }
        ["st", "ai", "url"] => {
            let _ = super::state::set_state(pool, chat_id, Some(&serde_json::json!({"flow": "ai_base_url"}))).await;
            vec![super::render::flow_prompt(chat_id, loc, loc.pick("Send the base URL.", "نشانی پایه را بفرستید."))]
        }
        ["st", "ai", "key"] => {
            let _ = super::state::set_state(pool, chat_id, Some(&serde_json::json!({"flow": "set_api_key"}))).await;
            vec![super::render::flow_prompt(chat_id, loc, loc.pick("Send the API key. I will delete your message.", "کلید API را بفرستید. پیام شما پاک می‌شود."))]
        }
        ["st", "ai", "keyclear"] => {
            let text = loc.pick("Clear the stored API key?", "کلید API ذخیره‌شده پاک شود؟").to_string();
            vec![Reply::with_keyboard(chat_id, text, vec![
                vec![button(loc.pick("Confirm", "تأیید"), "st:ai:keyclearok"), button(loc.pick("Cancel", "لغو"), "st:ai")],
            ])]
        }
        ["st", "ai", "keyclearok"] => {
            match crate::ai::commands::clear_key(pool, Some(loc.code().to_string())).await {
                Ok(_) => {
                    MmRepository::audit_as_staff(pool, Actor::Operator, "ai_key_removed", "settings", "ai", None, chat_id).await;
                    let (text, keyboard) = ai_screen(pool, &config, loc).await;
                    vec![Reply::with_keyboard(chat_id, text, keyboard)]
                }
                Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
            }
        }
        ["st", "ai", "test"] => test_connection(pool, chat_id, loc).await,
        ["st", "consent"] => {
            let (text, keyboard) = consent_screen(pool, &config, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        ["st", "consent", "ok"] => set_consent(pool, chat_id, true, loc).await,
        ["st", "consent", "no"] => set_consent(pool, chat_id, false, loc).await,
        ["st", "presets"] => {
            let (text, keyboard) = presets_screen(pool, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        ["st", "preset", "new"] => start_preset(pool, chat_id, loc).await,
        ["st", "preset", "del", id] => delete_preset(pool, chat_id, id, loc).await,
        ["st", "pf", "done"] => finish_preset(pool, chat_id, loc).await,
        ["st", "pf", index] => {
            let index = index.parse::<usize>().ok();
            match index {
                Some(index) => toggle_preset_field(pool, chat_id, loc, index).await,
                None => vec![Reply::text(chat_id, super::render::stale_button(loc))],
            }
        }
        ["st", "sharing"] => {
            let (text, keyboard) = sharing_screen(pool, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        ["st", "share", "name"] => toggle_first_name(pool, chat_id, loc).await,
        ["st", "share", index] => {
            let index = index.parse::<usize>().ok();
            match index {
                Some(index) => toggle_sharing(pool, chat_id, index, loc).await,
                None => vec![Reply::text(chat_id, super::render::stale_button(loc))],
            }
        }
        ["st", "reg"] => {
            let (text, keyboard) = registration_screen(pool, &config, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        ["st", "reg", "open"] => set_registration(pool, staff, chat_id, true, loc).await,
        ["st", "reg", "close"] => set_registration(pool, staff, chat_id, false, loc).await,
        ["st", "reg", "cap"] => {
            let _ = super::state::set_state(pool, chat_id, Some(&serde_json::json!({"flow": "reg_cap"}))).await;
            vec![super::render::flow_prompt(chat_id, loc, loc.pick("Send the daily registration cap.", "سقف روزانهٔ ثبت‌نام را بفرستید."))]
        }
        ["st", "block"] => {
            let (text, keyboard) = blocklist_screen(pool, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        ["st", "block", "add"] => {
            let _ = super::state::set_state(pool, chat_id, Some(&serde_json::json!({"flow": "block_add"}))).await;
            vec![super::render::flow_prompt(chat_id, loc, loc.pick("Send the numeric chat id.", "شناسهٔ عددی گفتگو را بفرستید."))]
        }
        ["st", "block", "un", id] => match id.parse::<i64>() {
            Ok(id) => unblock(pool, chat_id, id, loc).await,
            Err(_) => vec![Reply::text(chat_id, super::render::stale_button(loc))],
        },
        ["st", "intake"] => {
            let (text, keyboard) = intake_screen(pool, &config, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        ["st", "intake", "toggle"] => toggle_intake(pool, staff, chat_id, loc).await,
        ["st", "intake", "reset"] => reset_intake_screen(pool, staff, chat_id, loc).await,
        ["st", "intake", key] => {
            let _ = super::state::set_state(pool, chat_id, Some(&serde_json::json!({"flow": "intake_edit", "key": key}))).await;
            let text = match loc {
                Locale::En => format!("Send the new value for {key}."),
                Locale::Fa => format!("مقدار تازه برای {key} را بفرستید."),
            };
            vec![super::render::flow_prompt(chat_id, loc, text)]
        }
        ["st", "adv"] => {
            let (text, keyboard) = super::advanced::screen(loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        ["st", "adv", "rs"] => {
            let (text, keyboard) = super::advanced::rule_sets(pool, false, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        ["st", "adv", "rs", "1"] => {
            let (text, keyboard) = super::advanced::rule_sets(pool, true, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        ["st", "adv", "rsd", id] => super::advanced::download_rule_set(pool, chat_id, id, loc).await,
        ["st", "adv", "rsa", id, arch] => {
            let archived = *arch == "1";
            match crate::mm::rules_commands::archive_rule_set(pool, id, archived).await {
                Ok(()) => {
                    MmRepository::audit_as_staff(pool, Actor::Operator, "staff_config_archived", "settings", "rule_set", Some(if archived { "archived" } else { "restored" }), chat_id).await;
                    let (text, keyboard) = super::advanced::rule_sets(pool, false, loc).await;
                    vec![Reply::with_keyboard(chat_id, text, keyboard)]
                }
                Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
            }
        }
        ["st", "adv", "sc"] => {
            let (text, keyboard) = super::advanced::scoring_configs(pool, false, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        ["st", "adv", "sc", "1"] => {
            let (text, keyboard) = super::advanced::scoring_configs(pool, true, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        ["st", "adv", "scd", id] => super::advanced::download_scoring_config(pool, chat_id, id, loc).await,
        ["st", "adv", "sca", id, arch] => {
            let archived = *arch == "1";
            match crate::mm::scoring_config_commands::archive_scoring_config(pool, id, archived).await {
                Ok(()) => {
                    MmRepository::audit_as_staff(pool, Actor::Operator, "staff_config_archived", "settings", "scoring_config", Some(if archived { "archived" } else { "restored" }), chat_id).await;
                    let (text, keyboard) = super::advanced::scoring_configs(pool, false, loc).await;
                    vec![Reply::with_keyboard(chat_id, text, keyboard)]
                }
                Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
            }
        }
        ["st", "adv", "q"] => {
            let (text, keyboard) = super::advanced::instruments(pool, false, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        ["st", "adv", "q", "1"] => {
            let (text, keyboard) = super::advanced::instruments(pool, true, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        ["st", "adv", "qd", key] => super::advanced::download_instrument(pool, chat_id, key, loc).await,
        ["st", "adv", "qa", key, arch] => {
            let archived = *arch == "1";
            match crate::questionnaires::commands::archive_instrument(pool, key, archived, Some(loc.code().to_string())).await {
                Ok(()) => {
                    MmRepository::audit_as_staff(pool, Actor::Operator, "staff_config_archived", "settings", "instrument", Some(if archived { "archived" } else { "restored" }), chat_id).await;
                    let (text, keyboard) = super::advanced::instruments(pool, false, loc).await;
                    vec![Reply::with_keyboard(chat_id, text, keyboard)]
                }
                Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
            }
        }
        ["st", "adv", "f"] => super::advanced::fields(pool, chat_id, loc).await,
        ["st", "adv", "fd"] => super::advanced::download_fields(pool, chat_id, loc).await,
        ["st", "adv", "up"] => {
            let text = loc.pick("Choose what to upload.", "انتخاب کنید چه چیزی بارگذاری شود.").to_string();
            vec![Reply::with_keyboard(chat_id, text, super::advanced::upload_kinds(loc))]
        }
        ["st", "adv", "up", kind] => {
            let _ = super::state::set_state(pool, chat_id, Some(&serde_json::json!({"flow": "adv_upload", "kind": kind}))).await;
            vec![super::render::flow_prompt(chat_id, loc, loc.pick("Send the .json file.", "فایل .json را بفرستید."))]
        }
        ["st", "adv", "upok", token] => super::advanced::confirm_upload(pool, chat_id, token, loc).await,
        _ => return None,
    };
    Some(replies)
}

/// True when a settings flow is open (so the editor can route a document to advanced upload).
pub fn is_settings_flow(st: &Value) -> bool {
    matches!(
        st.get("flow").and_then(|v| v.as_str()).unwrap_or_default(),
        "set_api_key"
            | "ai_base_url"
            | "ai_model"
            | "budget_edit"
            | "reg_cap"
            | "block_add"
            | "intake_edit"
            | "preset_name"
    )
}

