//! Durable staff-inbox fan-out queue.
//!
//! The candidate side writes one row per event; the headless daemon pushes unpushed rows to every current staff
//! member. The candidate side therefore never needs to know the staff list, and a restart cannot lose an event.
//! The row carries a profile reference and a kind only; message text never enters this table.

use chrono::Utc;
use sqlx::{Row, SqlitePool};

use super::repository::ORG;

/// One queued inbox event.
#[derive(Debug, Clone)]
pub struct InboxEvent {
    pub id: i64,
    pub kind: String,
    pub profile_id: String,
    pub ref_id: Option<String>,
    pub created_at: String,
}

/// Append an event. The executor form lets a caller write the event in the same transaction as the change it
/// describes. `ref_id` is an opaque reference (a message id, a request id, a flag id or a match id), never text.
pub async fn record<'e, E>(executor: E, kind: &str, profile_id: &str, ref_id: Option<&str>) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query("INSERT INTO mm_staff_inbox_events (org_id, kind, profile_id, ref_id, created_at) VALUES (?, ?, ?, ?, ?)")
        .bind(ORG)
        .bind(kind)
        .bind(profile_id)
        .bind(ref_id)
        .bind(Utc::now().to_rfc3339())
        .execute(executor)
        .await?;
    Ok(())
}

/// Events not yet pushed, oldest first.
pub async fn unpushed(pool: &SqlitePool) -> Result<Vec<InboxEvent>, sqlx::Error> {
    let rows = sqlx::query("SELECT id, kind, profile_id, ref_id, created_at FROM mm_staff_inbox_events WHERE org_id = ? AND pushed_at IS NULL ORDER BY id")
        .bind(ORG)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .iter()
        .map(|row| InboxEvent {
            id: row.get("id"),
            kind: row.get("kind"),
            profile_id: row.get("profile_id"),
            ref_id: row.get("ref_id"),
            created_at: row.get("created_at"),
        })
        .collect())
}

/// Stamp one event as pushed. Only the push loop calls this.
pub async fn mark_pushed(pool: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE mm_staff_inbox_events SET pushed_at = ? WHERE id = ?")
        .bind(Utc::now().to_rfc3339())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Look one event up by id (used by the Open button on a pushed notice).
pub async fn get(pool: &SqlitePool, id: i64) -> Result<Option<InboxEvent>, sqlx::Error> {
    let row = sqlx::query("SELECT id, kind, profile_id, ref_id, created_at FROM mm_staff_inbox_events WHERE id = ? AND org_id = ?")
        .bind(id)
        .bind(ORG)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|row| InboxEvent {
        id: row.get("id"),
        kind: row.get("kind"),
        profile_id: row.get("profile_id"),
        ref_id: row.get("ref_id"),
        created_at: row.get("created_at"),
    }))
}
