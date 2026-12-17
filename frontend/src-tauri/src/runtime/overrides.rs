//! Bot-editable settings: a database override layer on top of `matchwise.toml`.
//!
//! The file supplies the defaults and a save from the staff bot writes one JSON value into `mm_settings_overrides`.
//! Boot and reload merge the two, so a reload never drops what the bot changed. Only the keys in [`KEYS`] are
//! honoured; every other key is ignored, which keeps the override table from becoming a second, unvalidated config.

use chrono::Utc;
use serde_json::Value;
use sqlx::SqlitePool;

use super::config::RuntimeConfig;

/// Every key a bot save may override. A value's JSON shape is the same as the field's TOML type.
pub const KEYS: &[&str] = &[
    "introductions.chat_window_hours",
    "ai.provider",
    "ai.model",
    "ai.base_url",
    "autonomy.level",
    "autonomy.model_calls_per_hour",
    "autonomy.model_calls_per_day",
    "autonomy.steps_per_run",
    "autonomy.profile_cooldown_minutes",
    "autonomy.profile_runs_per_day",
    "autonomy.open_introductions_per_profile",
    "autonomy.messages_per_candidate_per_day",
    "autonomy.follow_up_after_days",
    "autonomy.close_after_days",
    "autonomy.daily_spend_cap_usd",
    "telegram.open_registration",
    "telegram.max_registrations_per_day",
    "intake.enabled",
    "intake.channels",
    "intake.concurrency",
    "intake.model_calls_per_day",
    "intake.max_attempts",
    "intake.bundle_window_secs",
    "intake.quiet_secs",
];

pub fn is_known(key: &str) -> bool {
    KEYS.contains(&key)
}

#[derive(Debug, Clone)]
pub struct OverrideRow {
    pub key: String,
    pub value: Value,
    pub updated_at: String,
    pub staff_chat_id: Option<i64>,
}

/// Read every stored override. A row whose value is not valid JSON is skipped rather than failing the whole load.
pub async fn rows(pool: &SqlitePool) -> Result<Vec<OverrideRow>, String> {
    let raw: Vec<(String, String, String, Option<i64>)> =
        sqlx::query_as("SELECT key, value, updated_at, staff_chat_id FROM mm_settings_overrides ORDER BY key")
            .fetch_all(pool)
            .await
            .map_err(|e| e.to_string())?;
    Ok(raw
        .into_iter()
        .filter_map(|(key, value, updated_at, staff_chat_id)| {
            serde_json::from_str::<Value>(&value)
                .ok()
                .map(|value| OverrideRow { key, value, updated_at, staff_chat_id })
        })
        .collect())
}

/// The override key names only. Never the values: `doctor` reports these.
pub async fn names(pool: &SqlitePool) -> Result<Vec<String>, String> {
    Ok(sqlx::query_scalar("SELECT key FROM mm_settings_overrides ORDER BY key")
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?)
}

/// Apply the stored overrides to a copy of the file configuration.
pub async fn effective(file: &RuntimeConfig, pool: &SqlitePool) -> Result<RuntimeConfig, String> {
    let mut config = file.clone();
    for row in rows(pool).await? {
        if is_known(&row.key) {
            apply(&mut config, &row.key, &row.value)?;
        }
    }
    Ok(config)
}

/// Write one override. The caller validates the merged configuration before relying on it.
pub async fn set(pool: &SqlitePool, key: &str, value: &Value, staff_chat_id: Option<i64>) -> Result<(), String> {
    if !is_known(key) {
        return Err(format!("{key} is not an overridable setting"));
    }
    sqlx::query(
        "INSERT INTO mm_settings_overrides (key, value, updated_at, staff_chat_id) VALUES (?, ?, ?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at, staff_chat_id = excluded.staff_chat_id",
    )
    .bind(key)
    .bind(value.to_string())
    .bind(Utc::now().to_rfc3339())
    .bind(staff_chat_id)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Remove one override, restoring the file value.
pub async fn remove(pool: &SqlitePool, key: &str) -> Result<(), String> {
    sqlx::query("DELETE FROM mm_settings_overrides WHERE key = ?")
        .bind(key)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Remove every override (used by "Reset to file" on the intake screen).
pub async fn remove_prefix(pool: &SqlitePool, prefix: &str) -> Result<(), String> {
    sqlx::query("DELETE FROM mm_settings_overrides WHERE key LIKE ?")
        .bind(format!("{prefix}%"))
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn parse<T: serde::de::DeserializeOwned>(key: &str, value: &Value) -> Result<T, String> {
    serde_json::from_value(value.clone()).map_err(|e| format!("{key}: {e}"))
}

/// Apply one override value to `config`. Type mismatches are errors, never silent no-ops.
pub fn apply(config: &mut RuntimeConfig, key: &str, value: &Value) -> Result<(), String> {
    match key {
        "introductions.chat_window_hours" => {
            let hours: u32 = parse(key, value)?;
            if hours == 0 { return Err(format!("{key} must be positive")); }
            config.introductions.chat_window_hours = hours;
        }
        "ai.provider" => config.ai.provider = parse(key, value)?,
        "ai.model" => config.ai.model = parse(key, value)?,
        "ai.base_url" => config.ai.base_url = parse(key, value)?,
        "autonomy.level" => config.autonomy.level = parse(key, value)?,
        "autonomy.model_calls_per_hour" => config.autonomy.model_calls_per_hour = parse(key, value)?,
        "autonomy.model_calls_per_day" => config.autonomy.model_calls_per_day = parse(key, value)?,
        "autonomy.steps_per_run" => config.autonomy.steps_per_run = parse(key, value)?,
        "autonomy.profile_cooldown_minutes" => config.autonomy.profile_cooldown_minutes = parse(key, value)?,
        "autonomy.profile_runs_per_day" => config.autonomy.profile_runs_per_day = parse(key, value)?,
        "autonomy.open_introductions_per_profile" => config.autonomy.open_introductions_per_profile = parse(key, value)?,
        "autonomy.messages_per_candidate_per_day" => config.autonomy.messages_per_candidate_per_day = parse(key, value)?,
        "autonomy.follow_up_after_days" => config.autonomy.follow_up_after_days = parse(key, value)?,
        "autonomy.close_after_days" => config.autonomy.close_after_days = parse(key, value)?,
        "autonomy.daily_spend_cap_usd" => config.autonomy.daily_spend_cap_usd = parse(key, value)?,
        "telegram.open_registration" => config.telegram.open_registration = parse(key, value)?,
        "telegram.max_registrations_per_day" => config.telegram.max_registrations_per_day = parse(key, value)?,
        "intake.enabled" => config.intake.enabled = parse(key, value)?,
        "intake.channels" => config.intake.channels = parse(key, value)?,
        "intake.concurrency" => config.intake.concurrency = parse(key, value)?,
        "intake.model_calls_per_day" => config.intake.model_calls_per_day = parse(key, value)?,
        "intake.max_attempts" => config.intake.max_attempts = parse(key, value)?,
        "intake.bundle_window_secs" => config.intake.bundle_window_secs = parse(key, value)?,
        "intake.quiet_secs" => config.intake.quiet_secs = parse(key, value)?,
        other => return Err(format!("{other} is not an overridable setting")),
    }
    Ok(())
}

/// The value one key has in `config`, as JSON. Used to show the effective value and to compare a reset.
pub fn value_of(config: &RuntimeConfig, key: &str) -> Option<Value> {
    let value = match key {
        "introductions.chat_window_hours" => Value::from(config.introductions.chat_window_hours),
        "ai.provider" => Value::String(config.ai.provider.clone()),
        "ai.model" => Value::String(config.ai.model.clone()),
        "ai.base_url" => Value::String(config.ai.base_url.clone()),
        "autonomy.level" => Value::String(config.autonomy.level.clone()),
        "autonomy.model_calls_per_hour" => Value::from(config.autonomy.model_calls_per_hour),
        "autonomy.model_calls_per_day" => Value::from(config.autonomy.model_calls_per_day),
        "autonomy.steps_per_run" => Value::from(config.autonomy.steps_per_run),
        "autonomy.profile_cooldown_minutes" => Value::from(config.autonomy.profile_cooldown_minutes),
        "autonomy.profile_runs_per_day" => Value::from(config.autonomy.profile_runs_per_day),
        "autonomy.open_introductions_per_profile" => Value::from(config.autonomy.open_introductions_per_profile),
        "autonomy.messages_per_candidate_per_day" => Value::from(config.autonomy.messages_per_candidate_per_day),
        "autonomy.follow_up_after_days" => Value::from(config.autonomy.follow_up_after_days),
        "autonomy.close_after_days" => Value::from(config.autonomy.close_after_days),
        "autonomy.daily_spend_cap_usd" => Value::from(config.autonomy.daily_spend_cap_usd),
        "telegram.open_registration" => Value::from(config.telegram.open_registration),
        "telegram.max_registrations_per_day" => Value::from(config.telegram.max_registrations_per_day),
        "intake.enabled" => Value::from(config.intake.enabled),
        "intake.channels" => serde_json::to_value(&config.intake.channels).ok()?,
        "intake.concurrency" => Value::from(config.intake.concurrency),
        "intake.model_calls_per_day" => Value::from(config.intake.model_calls_per_day),
        "intake.max_attempts" => Value::from(config.intake.max_attempts),
        "intake.bundle_window_secs" => Value::from(config.intake.bundle_window_secs),
        "intake.quiet_secs" => Value::from(config.intake.quiet_secs),
        _ => return None,
    };
    Some(value)
}

/// A display string for a value, without quotes around strings.
pub fn display(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(display).collect::<Vec<_>>().join(","),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_known_key_has_a_value_and_round_trips() {
        let config = RuntimeConfig::default();
        for key in KEYS {
            let value = value_of(&config, key).unwrap_or_else(|| panic!("{key} has no value"));
            let mut copy = config.clone();
            apply(&mut copy, key, &value).unwrap_or_else(|e| panic!("{key}: {e}"));
            assert_eq!(copy, config, "{key}");
        }
    }

    #[test]
    fn an_unknown_key_is_refused() {
        let mut config = RuntimeConfig::default();
        assert!(apply(&mut config, "server.data_dir", &Value::String("/x".into())).is_err());
    }
}
