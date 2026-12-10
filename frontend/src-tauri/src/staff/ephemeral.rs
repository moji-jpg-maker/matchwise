//! Short-lived staff messages (a revealed value). The worker records the message id; a sweeper deletes the message
//! after its delay, and again at startup so a restart does not leave a revealed value on screen.

use chrono::{Duration, Utc};
use sqlx::SqlitePool;

use crate::telegram::api::TelegramApi;

pub async fn record(pool: &SqlitePool, chat_id: i64, message_id: i64, delete_after_secs: i64) -> Result<(), sqlx::Error> {
    let delete_after = (Utc::now() + Duration::seconds(delete_after_secs.max(1))).to_rfc3339();
    sqlx::query("INSERT INTO mm_staff_ephemeral (chat_id, message_id, delete_after) VALUES (?, ?, ?)")
        .bind(chat_id)
        .bind(message_id)
        .bind(delete_after)
        .execute(pool)
        .await?;
    Ok(())
}

/// Delete every message whose delay has passed. Returns how many were removed.
pub async fn sweep(pool: &SqlitePool, api: &dyn TelegramApi) -> Result<usize, String> {
    let now = Utc::now().to_rfc3339();
    let rows: Vec<(i64, i64, i64)> = sqlx::query_as("SELECT id, chat_id, message_id FROM mm_staff_ephemeral WHERE delete_after <= ?")
        .bind(&now)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
    let mut removed = 0;
    for (id, chat_id, message_id) in rows {
        let _ = api.delete_message(chat_id, message_id).await;
        sqlx::query("DELETE FROM mm_staff_ephemeral WHERE id = ?")
            .bind(id)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        removed += 1;
    }
    Ok(removed)
}
