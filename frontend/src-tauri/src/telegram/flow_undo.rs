//! Candidate Undo records use the negative of the private chat ID in the existing state table.
//! They survive navigation and are separate from the active conversation.

use super::{repo::{self, Link}, types::{button, Reply}};
use crate::mm::{match_repo::MatchRepo, photo_repo::{PhotoRepo, PhotoRow, PhotoStore}, repository::ORG};
use matchmaking_core::{autonomy::Actor, MatchStatus, Preference};
use super::engine::MAX_PREFERENCES;
use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};

#[derive(Serialize, Deserialize)]
enum Removed {
    Preference { value: Preference, index: usize },
    Photo(PhotoRow),
    Outcome { id: String, from: MatchStatus, to: MatchStatus, version: String },
}

#[derive(Serialize, Deserialize)]
struct Entry {
    token: String,
    profile: String,
    expires: i64,
    removed: Removed,
}

fn err(error: impl std::fmt::Display) -> String { error.to_string() }
fn now() -> i64 { chrono::Utc::now().timestamp_millis() }

async fn entries(conn: &mut SqliteConnection, key: i64) -> Result<Vec<Entry>, String> {
    let state: Option<String> = sqlx::query_scalar("SELECT state FROM mm_telegram_state WHERE chat_id=?")
        .bind(key).fetch_optional(conn).await.map_err(err)?;
    state.map(|state| serde_json::from_str(&state).map_err(err)).transpose().map(Option::unwrap_or_default)
}

async fn save(conn: &mut SqliteConnection, key: i64, entries: &[Entry]) -> Result<(), String> {
    if entries.is_empty() {
        sqlx::query("DELETE FROM mm_telegram_state WHERE chat_id=?").bind(key).execute(conn).await.map_err(err)?;
    } else {
        sqlx::query("INSERT INTO mm_telegram_state(chat_id,state,updated_at) VALUES(?,?,?)
            ON CONFLICT(chat_id) DO UPDATE SET state=excluded.state,updated_at=excluded.updated_at")
            .bind(key).bind(serde_json::to_string(entries).map_err(err)?).bind(repo::now_str()).execute(conn).await.map_err(err)?;
    }
    Ok(())
}

async fn queue(conn: &mut SqliteConnection, link: &Link, removed: Removed) -> Result<String, String> {
    let key = -link.chat_id;
    let mut entries = entries(conn, key).await?;
    let token = uuid::Uuid::new_v4().simple().to_string();
    entries.push(Entry { token: token.clone(), profile: link.profile_id.clone(), expires: now() + 30_000, removed });
    save(conn, key, &entries).await?;
    Ok(token)
}

async fn preferences(conn: &mut SqliteConnection, profile: &str) -> Result<Vec<Preference>, String> {
    let data: Option<String> = sqlx::query_scalar("SELECT data FROM mm_preferences WHERE profile_id=? AND org_id=?")
        .bind(profile).bind(ORG).fetch_optional(conn).await.map_err(err)?;
    data.map(|data| serde_json::from_str(&data).map_err(err)).transpose().map(Option::unwrap_or_default)
}

async fn save_preferences(conn: &mut SqliteConnection, profile: &str, prefs: &[Preference]) -> Result<(), String> {
    sqlx::query("UPDATE mm_preferences SET data=?,updated_at=? WHERE profile_id=? AND org_id=?")
        .bind(serde_json::to_string(prefs).map_err(err)?).bind(repo::now_str()).bind(profile).bind(ORG)
        .execute(conn).await.map_err(err)?;
    Ok(())
}

pub(super) async fn remove_preference(pool: &SqlitePool, link: &Link, id: &str) -> Result<Option<(String, usize)>, String> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(err)?;
    let mut prefs = preferences(&mut tx, &link.profile_id).await?;
    let Some(index) = prefs.iter().position(|pref| pref.id == id) else { return Ok(None) };
    let value = prefs.remove(index);
    save_preferences(&mut tx, &link.profile_id, &prefs).await.map_err(super::engine::save_error)?;
    let token = queue(&mut tx, link, Removed::Preference { value, index }).await?;
    tx.commit().await.map_err(err)?;
    Ok(Some((token, index)))
}

pub(super) async fn remove_photo(pool: &SqlitePool, link: &Link, id: &str) -> Result<Option<String>, String> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(err)?;
    let Some(photo) = PhotoRepo::take_on(&mut tx, &link.profile_id, id).await.map_err(err)? else { return Ok(None) };
    let token = queue(&mut tx, link, Removed::Photo(photo)).await?;
    tx.commit().await.map_err(err)?;
    Ok(Some(token))
}

pub(super) fn receipt(link: &Link, text: &str, token: &str) -> Reply {
    Reply::with_keyboard(link.chat_id, text, vec![vec![button(link.locale.pick("Undo", "بازگردانی"), format!("undo:{token}"))]])
}

pub(super) async fn record_reversible_outcome(pool: &SqlitePool, link: &Link, id: &str, from: MatchStatus, to: MatchStatus) -> Result<String, String> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(err)?;
    MatchRepo::record_transition_on(&mut tx, Actor::Candidate, id, from, to, None, None, None).await.map_err(err)?;
    let version: String = sqlx::query_scalar("SELECT updated_at FROM mm_matches WHERE id=?")
        .bind(id).fetch_one(&mut *tx).await.map_err(err)?;
    let token = queue(&mut tx, link, Removed::Outcome { id: id.into(), from, to, version }).await?;
    tx.commit().await.map_err(err)?;
    Ok(token)
}

pub(super) async fn restore(pool: &SqlitePool, link: &Link, token: &str) -> Result<Option<&'static str>, String> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(err)?;
    let key = -link.chat_id;
    let mut entries = entries(&mut tx, key).await?;
    let Some(index) = entries.iter().position(|entry| entry.token == token && entry.profile == link.profile_id && entry.expires > now()) else {
        return Ok(None);
    };
    let result = match entries.remove(index).removed {
        Removed::Preference { value, index } => {
            let mut prefs = preferences(&mut tx, &link.profile_id).await?;
            if prefs.len() >= MAX_PREFERENCES || prefs.iter().any(|pref| pref.id == value.id) { return Ok(None) }
            prefs.insert(index.min(prefs.len()), value);
            save_preferences(&mut tx, &link.profile_id, &prefs).await?;
            "prefs"
        }
        Removed::Photo(photo) => {
            if !PhotoRepo::restore_on(&mut tx, &photo).await.map_err(err)? { return Ok(None) }
            "photos"
        }
        Removed::Outcome { id, from, to, version } => {
            let current: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM mm_matches
                WHERE id=? AND status=? AND updated_at=? AND ? IN (profile_a, profile_b) AND hidden=0 AND hold_reason IS NULL)")
                .bind(&id).bind(to.as_str()).bind(version).bind(&link.profile_id).fetch_one(&mut *tx).await.map_err(err)?;
            if !current || !to.allowed_next().contains(&from) { return Ok(None) }
            MatchRepo::record_transition_on(&mut tx, Actor::Candidate, &id, to, from, None, None, None).await.map_err(err)?;
            "matches"
        }
    };
    save(&mut tx, key, &entries).await?;
    tx.commit().await.map_err(err)?;
    Ok(Some(result))
}

pub(super) async fn sweep(pool: &SqlitePool, store: &PhotoStore) -> Result<(), String> {
    let keys: Vec<i64> = sqlx::query_scalar("SELECT chat_id FROM mm_telegram_state WHERE chat_id < 0")
        .fetch_all(pool).await.map_err(err)?;
    let deadline = now();
    for key in keys {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(err)?;
        let mut records = entries(&mut tx, key).await?;
        let before = records.len();
        records.retain(|entry| {
            if entry.expires > deadline { return true }
            match &entry.removed {
                Removed::Photo(photo) => photo.stored_name.as_deref().is_some_and(|name| store.remove(&entry.profile, name).is_err()),
                Removed::Preference { .. } | Removed::Outcome { .. } => false,
            }
        });
        if records.len() != before { save(&mut tx, key, &records).await?; }
        tx.commit().await.map_err(err)?;
    }
    Ok(())
}
