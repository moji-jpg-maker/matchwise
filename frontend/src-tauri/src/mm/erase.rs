//! Erasing a person's data (M14 phase 6).
//!
//! One transaction removes the profile and every row that refers to it; the photo folder is removed after the
//! commit. Foreign-key cascades cover the tables that declare one, but the app does not rely on them: every table is
//! cleared explicitly, so the result is the same whether or not `PRAGMA foreign_keys` is on.
//!
//! A farewell row is written before the link is deleted, so the linked chat can still be told its data is gone. The
//! farewell carries no profile data: only the chat id, the language and a failure count.

use crate::mm::photo_repo::PhotoStore;
use crate::mm::repository::ORG;
use sqlx::SqlitePool;

/// Erase one profile and everything attached to it. Returns how many profile rows were removed (0 or 1).
pub async fn erase_profile(pool: &SqlitePool, store: &PhotoStore, profile_id: &str) -> Result<u64, String> {
    let err = |e: sqlx::Error| e.to_string();
    let link = crate::telegram::repo::link_by_profile(pool, profile_id).await.map_err(err)?;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(err)?;
    if let Some(link) = &link {
        // Queue the farewell first: once the link is gone there is no chat id left to address.
        sqlx::query("INSERT INTO mm_candidate_farewells (chat_id, locale, created_at) VALUES (?, ?, ?)")
            .bind(link.chat_id)
            .bind(link.locale.code())
            .bind(crate::telegram::repo::now_str())
            .execute(&mut *tx)
            .await
            .map_err(err)?;
        // Conversation state is keyed by chat, not profile, so it is not reached by the profile cascade.
        for statement in [
            "DELETE FROM mm_telegram_state WHERE chat_id IN (?1,-?1)",
            "DELETE FROM mm_telegram_chat_targets WHERE chat_id = ?",
            "DELETE FROM mm_telegram_ended_targets WHERE chat_id = ?",
            "DELETE FROM mm_match_chat_deliveries WHERE chat_id = ?",
        ] {
            sqlx::query(statement)
            .bind(link.chat_id)
            .execute(&mut *tx)
            .await
            .map_err(err)?;
        }
    }
    for sql in [
        "DELETE FROM mm_telegram_links WHERE profile_id = ?",
        "DELETE FROM mm_telegram_invites WHERE profile_id = ?",
        "DELETE FROM mm_outbox WHERE profile_id = ?",
        "DELETE FROM mm_telegram_messages WHERE profile_id = ?",
        "DELETE FROM mm_data_requests WHERE profile_id = ?",
        "DELETE FROM mm_profile_photos WHERE profile_id = ?",
        "DELETE FROM mm_registrations WHERE profile_id = ?",
        "DELETE FROM mm_invite_needed WHERE profile_id = ?",
        "DELETE FROM mm_preferences WHERE profile_id = ?",
        "DELETE FROM mm_questionnaire_responses WHERE profile_id = ?",
        "UPDATE mm_intake_queue SET status='cancelled', error='profile_deleted', text='', photos='[]', text_hash=NULL, profile_id=NULL, updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE profile_id = ?",
        "DELETE FROM mm_staff_inbox_events WHERE profile_id = ?",
        "DELETE FROM mm_agent_actions WHERE profile_id = ?",
        "DELETE FROM mm_intake_notes WHERE profile_id = ?",
    ] {
        sqlx::query(sql).bind(profile_id).execute(&mut *tx).await.map_err(err)?;
    }
    // Matches and everything recorded under them. The app runs without `PRAGMA foreign_keys`, so the cascades the
    // schema declares do not fire and these rows are cleared explicitly.
    for sql in [
        "DELETE FROM mm_agent_transition_undo WHERE event_id IN (SELECT id FROM mm_match_events WHERE match_id IN (SELECT id FROM mm_matches WHERE profile_a = ? OR profile_b = ?))",
        "DELETE FROM mm_match_events WHERE match_id IN (SELECT id FROM mm_matches WHERE profile_a = ? OR profile_b = ?)",
        "DELETE FROM mm_match_chat_deliveries WHERE match_id IN (SELECT id FROM mm_matches WHERE profile_a = ? OR profile_b = ?)",
        "DELETE FROM mm_telegram_chat_targets WHERE match_id IN (SELECT id FROM mm_matches WHERE profile_a = ? OR profile_b = ?)",
        "DELETE FROM mm_match_notes WHERE match_id IN (SELECT id FROM mm_matches WHERE profile_a = ? OR profile_b = ?)",
        "DELETE FROM mm_match_snapshots WHERE match_id IN (SELECT id FROM mm_matches WHERE profile_a = ? OR profile_b = ?)",
    ] {
        sqlx::query(sql).bind(profile_id).bind(profile_id).execute(&mut *tx).await.map_err(err)?;
    }
    // AI artefacts: suggestions and runs for this profile or for any of its matches.
    sqlx::query(
        "DELETE FROM mm_ai_suggestions WHERE profile_id = ? OR run_id IN (SELECT id FROM mm_ai_runs WHERE profile_id = ? OR match_id IN (SELECT id FROM mm_matches WHERE profile_a = ? OR profile_b = ?))",
    )
    .bind(profile_id)
    .bind(profile_id)
    .bind(profile_id)
    .bind(profile_id)
    .execute(&mut *tx)
    .await
    .map_err(err)?;
    sqlx::query("DELETE FROM mm_ai_runs WHERE profile_id = ? OR match_id IN (SELECT id FROM mm_matches WHERE profile_a = ? OR profile_b = ?)")
        .bind(profile_id)
        .bind(profile_id)
        .bind(profile_id)
        .execute(&mut *tx)
        .await
        .map_err(err)?;
    sqlx::query("DELETE FROM mm_exposure WHERE profile_id = ? OR candidate_id = ?")
        .bind(profile_id)
        .bind(profile_id)
        .execute(&mut *tx)
        .await
        .map_err(err)?;
    // Agent runtime rows, which hold observations and budget receipts for this profile.
    for sql in [
        "DELETE FROM mm_agent_work WHERE profile_id = ?",
        "DELETE FROM mm_agent_messages WHERE profile_id = ?",
        "DELETE FROM mm_reminder_history WHERE profile_id = ?",
        "DELETE FROM mm_agent_inbound WHERE profile_id = ?",
        "DELETE FROM mm_agent_model_calls WHERE run_id IN (SELECT id FROM mm_agent_runs WHERE profile_id = ?)",
        "DELETE FROM mm_agent_steps WHERE run_id IN (SELECT id FROM mm_agent_runs WHERE profile_id = ?)",
        "DELETE FROM mm_agent_runs WHERE profile_id = ?",
    ] {
        sqlx::query(sql).bind(profile_id).execute(&mut *tx).await.map_err(err)?;
    }
    sqlx::query("DELETE FROM mm_matches WHERE profile_a = ? OR profile_b = ?")
        .bind(profile_id)
        .bind(profile_id)
        .execute(&mut *tx)
        .await
        .map_err(err)?;
    sqlx::query("DELETE FROM mm_duplicate_flags WHERE profile_id = ? OR other_profile_id = ?")
        .bind(profile_id)
        .bind(profile_id)
        .execute(&mut *tx)
        .await
        .map_err(err)?;
    sqlx::query("DELETE FROM mm_ai_log WHERE profile_a = ? OR profile_b = ?")
        .bind(profile_id)
        .bind(profile_id)
        .execute(&mut *tx)
        .await
        .map_err(err)?;
    let removed = sqlx::query("DELETE FROM mm_profiles WHERE id = ? AND org_id = ?")
        .bind(profile_id)
        .bind(ORG)
        .execute(&mut *tx)
        .await
        .map_err(err)?
        .rows_affected();
    tx.commit().await.map_err(err)?;
    if removed > 0 {
        // The rows are gone; the files are not. A folder that is already gone is not an error.
        let _ = store.remove_profile(profile_id);
    }
    Ok(removed)
}
