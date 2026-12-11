//! Held introductions for people who have no Telegram link yet.
//!
//! When an introduction would be sent to a side with no link at all, the pair is held: an open
//! `mm_invite_needed` row and an inbox event are written, and the transition is refused. Once that person claims an
//! invite and consents, [`release`] resolves the rows and wakes the agent for both sides; the agent then proposes the
//! introduction through its normal, fully-checked path.

use chrono::Utc;
use sqlx::SqlitePool;

use super::inbox;
use super::match_repo::MatchRow;
use super::repository::ORG;

/// Whether the profile has any Telegram link at all (consented or not).
pub async fn has_link(pool: &SqlitePool, profile_id: &str) -> Result<bool, String> {
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_telegram_links WHERE profile_id = ?")
        .bind(profile_id)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(count > 0)
}

/// The sides of a match with no link at all, in a stable order.
pub async fn unlinked_sides(pool: &SqlitePool, m: &MatchRow) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for side in [&m.profile_a, &m.profile_b] {
        if !has_link(pool, side).await? {
            out.push(side.clone());
        }
    }
    Ok(out)
}

/// Raise (idempotently) an invite-needed item for every unlinked side of the pair. Returns how many sides were
/// unlinked. The unique partial index keeps a second call from adding another open row.
pub async fn hold_for_invite(pool: &SqlitePool, m: &MatchRow) -> Result<usize, String> {
    let sides = unlinked_sides(pool, m).await?;
    for side in &sides {
        let open: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM mm_invite_needed WHERE org_id = ? AND profile_id = ? AND match_id = ? AND resolved_at IS NULL",
        )
        .bind(ORG)
        .bind(side)
        .bind(&m.id)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
        if open > 0 {
            continue;
        }
        sqlx::query("INSERT INTO mm_invite_needed (org_id, profile_id, match_id, created_at) VALUES (?, ?, ?, ?)")
            .bind(ORG)
            .bind(side)
            .bind(&m.id)
            .bind(Utc::now().to_rfc3339())
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        inbox::record(pool, "invite_needed", side, Some(&m.id))
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(sides.len())
}

/// Resolve this profile's open invite-needed rows and wake the agent for the profile and the other side of each
/// held match. Called when consent is recorded, from both the invite-consent path and the registration path.
/// Returns the match ids that were released.
pub async fn release(pool: &SqlitePool, profile_id: &str) -> Result<Vec<String>, String> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, match_id FROM mm_invite_needed WHERE org_id = ? AND profile_id = ? AND resolved_at IS NULL",
    )
    .bind(ORG)
    .bind(profile_id)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let mut released = Vec::new();
    for (id, match_id) in rows {
        sqlx::query("UPDATE mm_invite_needed SET resolved_at = ? WHERE id = ? AND resolved_at IS NULL")
            .bind(Utc::now().to_rfc3339())
            .bind(id)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        let other: Option<String> = sqlx::query_scalar(
            "SELECT CASE WHEN profile_a = ? THEN profile_b ELSE profile_a END FROM mm_matches WHERE id = ?",
        )
        .bind(profile_id)
        .bind(&match_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
        crate::agent::scheduler::enqueue(pool, profile_id, crate::agent::scheduler::Trigger::Registration).await?;
        if let Some(other) = other {
            crate::agent::scheduler::enqueue(pool, &other, crate::agent::scheduler::Trigger::Registration).await?;
        }
        released.push(match_id);
    }
    Ok(released)
}

/// Open invite-needed items, newest first, joined with the other side of the match.
#[derive(Debug, Clone)]
pub struct InviteItem {
    pub id: i64,
    pub profile_id: String,
    pub match_id: String,
    pub other_profile_id: String,
    pub created_at: String,
}

pub async fn open_items(pool: &SqlitePool) -> Result<Vec<InviteItem>, String> {
    let rows = sqlx::query(
        "SELECT i.id, i.profile_id, i.match_id, i.created_at,
                CASE WHEN m.profile_a = i.profile_id THEN m.profile_b ELSE m.profile_a END AS other_profile_id
         FROM mm_invite_needed i JOIN mm_matches m ON m.id = i.match_id
         WHERE i.org_id = ? AND i.resolved_at IS NULL ORDER BY i.id DESC",
    )
    .bind(ORG)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    use sqlx::Row;
    Ok(rows
        .iter()
        .map(|row| InviteItem {
            id: row.get("id"),
            profile_id: row.get("profile_id"),
            match_id: row.get("match_id"),
            other_profile_id: row.get("other_profile_id"),
            created_at: row.get("created_at"),
        })
        .collect())
}

pub async fn open_count(pool: &SqlitePool) -> Result<i64, String> {
    sqlx::query_scalar("SELECT count(*) FROM mm_invite_needed WHERE org_id = ? AND resolved_at IS NULL")
        .bind(ORG)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())
}
