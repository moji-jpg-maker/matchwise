//! Per-chat state for the staff bot, kept in `mm_staff_state`. The home menu is edited in place through the
//! stored `menu_message_id`; the locale survives a restart.

use chrono::Utc;
use matchmaking_core::Locale;
use sqlx::SqlitePool;

fn now() -> String {
    Utc::now().to_rfc3339()
}

fn bad(msg: impl Into<String>) -> sqlx::Error {
    sqlx::Error::Protocol(msg.into())
}

/// The stored row for one staff chat.
#[derive(Debug, Clone)]
pub struct StaffState {
    pub chat_id: i64,
    pub locale: Locale,
    pub state: Option<serde_json::Value>,
    pub menu_message_id: Option<i64>,
    /// When this row last changed. An open flow older than [`FLOW_TTL_SECS`] is treated as abandoned.
    pub updated_at: Option<String>,
}

/// How long an open staff flow may sit before the next message cancels it.
pub const FLOW_TTL_SECS: i64 = 30 * 60;

impl StaffState {
    /// The flow an open row carries, if any.
    pub fn flow(&self) -> Option<&str> {
        self.state.as_ref().and_then(|s| s.get("flow")).and_then(|v| v.as_str())
    }

    /// Whether the open flow has been idle longer than [`FLOW_TTL_SECS`].
    pub fn flow_expired(&self) -> bool {
        if self.state.is_none() {
            return false;
        }
        let Some(at) = self.updated_at.as_deref() else { return false };
        let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(at) else { return false };
        Utc::now().signed_duration_since(parsed.with_timezone(&Utc)).num_seconds() > FLOW_TTL_SECS
    }
}

pub async fn get(pool: &SqlitePool, chat_id: i64) -> Result<Option<StaffState>, sqlx::Error> {
    let row = sqlx::query("SELECT chat_id, locale, state, menu_message_id, updated_at FROM mm_staff_state WHERE chat_id = ?")
        .bind(chat_id)
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else { return Ok(None) };
    use sqlx::Row;
    let state: Option<String> = row.get("state");
    Ok(Some(StaffState {
        chat_id: row.get("chat_id"),
        locale: Locale::parse_or_default(&row.get::<String, _>("locale")),
        state: state.map(|s| serde_json::from_str(&s).map_err(|e| bad(e.to_string()))).transpose()?,
        menu_message_id: row.get("menu_message_id"),
        updated_at: row.get("updated_at"),
    }))
}

/// The chat's locale, Persian by default.
pub async fn locale(pool: &SqlitePool, chat_id: i64) -> Result<Locale, sqlx::Error> {
    Ok(get(pool, chat_id).await?.map(|s| s.locale).unwrap_or(Locale::Fa))
}

async fn ensure_row(pool: &SqlitePool, chat_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO mm_staff_state (chat_id, locale, updated_at) VALUES (?, 'fa', ?) ON CONFLICT(chat_id) DO NOTHING")
        .bind(chat_id)
        .bind(now())
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn set_locale(pool: &SqlitePool, chat_id: i64, locale: Locale) -> Result<(), sqlx::Error> {
    ensure_row(pool, chat_id).await?;
    sqlx::query("UPDATE mm_staff_state SET locale = ?, updated_at = ? WHERE chat_id = ?")
        .bind(locale.code())
        .bind(now())
        .bind(chat_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn set_menu_message(pool: &SqlitePool, chat_id: i64, message_id: i64) -> Result<(), sqlx::Error> {
    ensure_row(pool, chat_id).await?;
    sqlx::query("UPDATE mm_staff_state SET menu_message_id = ?, updated_at = ? WHERE chat_id = ?")
        .bind(message_id)
        .bind(now())
        .bind(chat_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn set_state(pool: &SqlitePool, chat_id: i64, state: Option<&serde_json::Value>) -> Result<(), sqlx::Error> {
    ensure_row(pool, chat_id).await?;
    let text = state.map(|s| s.to_string());
    sqlx::query("UPDATE mm_staff_state SET state = ?, updated_at = ? WHERE chat_id = ?")
        .bind(text)
        .bind(now())
        .bind(chat_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn clear_state(pool: &SqlitePool, chat_id: i64) -> Result<(), sqlx::Error> {
    set_state(pool, chat_id, None).await
}
